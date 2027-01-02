//! Automatic garbage collection of the build-dir.
//!
//! Every distinct set of features, profile settings, `RUSTFLAGS` or compiler
//! version produces new build units (see `compute_metadata`) instead of
//! overwriting old ones, so without cleanup the build-dir only ever grows.
//!
//! After each successful build this module:
//!
//! 1. Marks every build unit of the current unit graph as used by touching
//!    `<build-unit>/.cargo-last-use`.
//! 2. At most once per `build.gc.frequency`, collects the whole build-dir of
//!    the workspace (every `[<target>]/<profile>/` in it) as one pool. Oldest
//!    first, it removes
//!    * build units (`build/<pkg>/<hash>/`) not used for `build.gc.max-unused`,
//!    * incremental session dirs (`incremental/<crate>-<id>/`) likewise, and
//!      all but the [`KEEP_INCREMENTAL`] most recent of each crate (every
//!      checkout, feature set and profile gets its own),
//!    * leftovers from the old layout (`deps/`, `.fingerprint/`,
//!      `build/<pkg>-<hash>/`),
//!
//!    * entries of `tmp/` (`CARGO_TARGET_TMPDIR`, which tests write to and
//!      nothing cleans) unused for `build.gc.max-unused`,
//!
//!    then keeps removing the least recently used ones while the build-dir is
//!    larger than `build.gc.max-size`.
//! 3. In the same pass, removes the binaries and libraries in the target-dir
//!    (`./target/<profile>/`) that no build unit holds any more: they are
//!    hard links to a unit's outputs, so they cost nothing until the unit is
//!    collected, and then keep its whole size alive. Only files unchanged for
//!    `build.gc.max-unused` are removed; a build links them again.
//!
//! The build-dir shared by all projects for registry and git dependencies
//! (see [`Workspace::shared_deps_dir`]) is collected the same way, after the
//! build-dir of the workspace, with its own limits: units unused for
//! `build.gc.shared-max-unused` (7 days by default) are removed, then the least
//! recently used ones while it is larger than `build.gc.shared-max-size`
//! (50 GiB by default). Projects use it at different times, so a day without
//! a build of one project must not throw away its dependencies.
//!
//! A dependency is rebuilt in a new unit whenever anything below it changes
//! (a `cargo update`, another project's lockfile, a new upstream snapshot), so
//! the shared build-dir collects many variants of the same crate with the same
//! features and flags. Each unit records that variant (`.cargo-variant`); a
//! unit whose variant a newer unit has built since is removed after
//! `build.gc.max-unused` instead of `build.gc.shared-max-unused`. The newest
//! unit of each variant still waits the full week.
//!
//! In the same pass, the build-dirs of other projects in
//! `{cargo-cache-home}/targets/` are collected too, since nothing else would
//! ever collect a project that is not built again (a deleted checkout, a
//! repository you stopped working on, the worktree of a finished task):
//!
//! * a project no build has used for `build.gc.max-unused` loses its
//!   incremental dirs (they only speed up the next edit, and are usually the
//!   larger part of a project) and stale `tmp/` entries; its units stay, so
//!   coming back to it rebuilds nothing,
//! * one no build has used for `build.gc.shared-max-unused` is removed whole;
//!   its dependencies are gone from the shared build-dir by then anyway,
//! * then the least recently built ones are removed whole while all of them
//!   together are larger than `build.gc.projects-max-size` (50 GiB by
//!   default), except those built within the last 6 hours, so that working
//!   on more projects than fit does not rebuild them over and over. Projects
//!   whose recorded source workspaces are all gone on disk are evicted first
//!   and do not get the 6-hour protection window,
//! * and while the disk has less than 5% free (at most 20 GiB), the least
//!   recently built ones go whatever their age (orphans first): a full disk
//!   fails every build. `projects-max-size = "none"` turns both off.
//!
//! Directories a Cargo without this build-dir (e.g. the rustup proxy's) left
//! in the target-dir (`./target/<profile>/{deps,incremental,build,.fingerprint}`)
//! are removed once nothing has written to them for an hour: this Cargo never
//! uses them, so nothing else would remove them.
//!
//! Units of the current build are never removed, nor are units another Cargo
//! holds a lock on (`-Zfine-grain-locking` keeps a shared lock on every unit
//! a build uses), nor incremental dirs a running rustc has locked.
//! Removing anything else is always safe: at worst it is rebuilt. Only the
//! new build-dir layout is handled.
//!
//! [`Workspace::shared_deps_dir`]: crate::workspace::Workspace::shared_deps_dir

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use cargo_util::paths;
use filetime::FileTime;
use tracing::debug;

use crate::compiler::BuildRunner;
use crate::compiler::fingerprint;
use crate::compiler::locking::{GC_LOCK_FILE, is_gc_lock_file, unit_gc_lock_path};
use crate::compiler::shared_units::{self, OUT_LINKS_DIR, VARIANTS_DIR};
use crate::util::flock;
use crate::util::time_span::maybe_parse_time_span;
use crate::util::{CargoResult, FileLock, Filesystem, HumanBytes};
use crate::workspace::Workspace;
use crate::workspace::features;
use crate::workspace::gc::parse_human_size;
use cargo_util::collections::{HashMap, HashSet};

/// Marker touched in every build unit used by a build.
const LAST_USE_FILE: &str = ".cargo-last-use";
/// What a path package's unit is built as apart from its files and those of
/// its dependencies, see [`collect_superseded`].
const SLOT_FILE: &str = ".cargo-slot";
/// The checkouts that used a path package's unit, one per line.
const USERS_FILE: &str = ".cargo-users";
/// The crate, target, features, profile and flags of a shared unit: what
/// stays the same when only its dependencies change.
const VARIANT_FILE: &str = ".cargo-variant";
/// Marker recording when a build-dir was last collected.
const LAST_GC_FILE: &str = ".cargo-gc-last";
/// `<unix seconds> <bytes>` lines: what each recent build used.
const BUILD_SIZES_FILE: &str = ".cargo-gc-sizes";
/// The size of a whole project build-dir when it was last measured.
const SIZE_CACHE_FILE: &str = ".cargo-gc-du";
/// Canonical workspace roots that have built into this build-dir, one per line.
const WORKSPACES_FILE: &str = ".cargo-gc-workspaces";
/// Lock serializing updates to [`WORKSPACES_FILE`] across concurrent checkouts.
const WORKSPACES_LOCK_FILE: &str = ".cargo-gc-workspaces.lock";
/// Prefix of per-checkout lock files created by `layout::lock_checkout`.
const CHECKOUT_LOCK_PREFIX: &str = ".cargo-checkout-lock-";
/// Prefix of per-project build-dir lifecycle lock files stored in `targets/`,
/// outside the removable project directory.
const PROJECT_LOCK_PREFIX: &str = ".cargo-project-lock-";
/// Sentinel written to [`WORKSPACES_FILE`] when a checkout path cannot be
/// encoded losslessly on this platform, keeping the build-dir conservatively
/// non-orphan.
const UNTRACKED_WORKSPACE_MARKER: &str = "untracked";
#[cfg(unix)]
const UNIX_HEX_PREFIX: &str = "unix-hex:";

const DEFAULT_MAX_UNUSED: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_SHARED_MAX_UNUSED: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const DEFAULT_SHARED_MAX_SIZE: u64 = 50 * 1024 * 1024 * 1024;
const DEFAULT_PROJECTS_MAX_SIZE: u64 = 50 * 1024 * 1024 * 1024;
/// Projects built this recently are kept over `build.gc.projects-max-size`.
const RECENT_PROJECT: Duration = Duration::from_secs(6 * 60 * 60);
/// The most free space a collection keeps on the disk, see [`min_free_space`].
const MAX_MIN_FREE_SPACE: u64 = 20 * 1024 * 1024 * 1024;
/// How long the target-dir directories of another Cargo must be left alone
/// before they are removed, so that a build running with it is not disturbed.
const FOREIGN_OUTPUTS_MAX_UNUSED: Duration = Duration::from_secs(60 * 60);
const DEFAULT_FREQUENCY: Duration = Duration::from_secs(60 * 60);
/// Shorter retry cooldown when GC left a build-dir over budget because
/// concurrent builds held locks on remaining units.
const RETRY_DELAY: Duration = Duration::from_secs(60);
/// Incremental dirs kept per crate name, the most recently used first.
const KEEP_INCREMENTAL: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
enum MaxSize {
    None,
    Bytes(u64),
    /// Twice the largest build within `max-unused`: bounded by the project's
    /// own size, with room for one more configuration (e.g. `test` or another
    /// worktree), and not shrunk by a small build such as a one-crate check.
    Auto,
}

#[derive(Debug, PartialEq)]
struct GcSettings {
    max_unused: Duration,
    max_size: MaxSize,
    /// Age limit for the shared build-dir and for whole idle projects.
    shared_max_unused: Duration,
    /// Limit for the shared build-dir; `Auto` is not used there.
    shared_max_size: MaxSize,
    /// Limit for the build-dirs of all other projects together; `Auto` is not
    /// used there.
    projects_max_size: MaxSize,
    /// `None` means never collect.
    frequency: Option<Duration>,
}

impl Default for GcSettings {
    fn default() -> Self {
        GcSettings {
            max_unused: DEFAULT_MAX_UNUSED,
            max_size: MaxSize::Auto,
            shared_max_unused: DEFAULT_SHARED_MAX_UNUSED,
            shared_max_size: MaxSize::Bytes(DEFAULT_SHARED_MAX_SIZE),
            projects_max_size: MaxSize::Bytes(DEFAULT_PROJECTS_MAX_SIZE),
            frequency: Some(DEFAULT_FREQUENCY),
        }
    }
}

impl GcSettings {
    fn from_config(build_runner: &BuildRunner<'_, '_>) -> CargoResult<Option<GcSettings>> {
        let Some(cfg) = &build_runner.bcx.gctx.build_config()?.gc else {
            return Ok(Some(GcSettings::default()));
        };
        if cfg.enabled == Some(false) {
            return Ok(None);
        }
        let span = |key: &str, value: &str| {
            maybe_parse_time_span(value).ok_or_else(|| {
                anyhow::format_err!(
                    "config option `build.gc.{key}` expected a value of the form \
                     \"N seconds/minutes/days/weeks/months\", got: {value:?}"
                )
            })
        };
        let max_unused = match cfg.max_unused.as_deref() {
            None => DEFAULT_MAX_UNUSED,
            Some(s) => span("max-unused", s)?,
        };
        let max_size = match cfg.max_size.as_deref() {
            None | Some("auto") => MaxSize::Auto,
            Some("none") => MaxSize::None,
            Some(s) => MaxSize::Bytes(parse_human_size(s)?),
        };
        let shared_max_unused = match cfg.shared_max_unused.as_deref() {
            None => DEFAULT_SHARED_MAX_UNUSED,
            Some(s) => span("shared-max-unused", s)?,
        };
        let shared_max_size = match cfg.shared_max_size.as_deref() {
            None => MaxSize::Bytes(DEFAULT_SHARED_MAX_SIZE),
            Some("none") => MaxSize::None,
            Some(s) => MaxSize::Bytes(parse_human_size(s)?),
        };
        let projects_max_size = match cfg.projects_max_size.as_deref() {
            None => MaxSize::Bytes(DEFAULT_PROJECTS_MAX_SIZE),
            Some("none") => MaxSize::None,
            Some(s) => MaxSize::Bytes(parse_human_size(s)?),
        };
        let frequency = match cfg.frequency.as_deref() {
            None => Some(DEFAULT_FREQUENCY),
            Some("never") => None,
            Some("always") => Some(Duration::ZERO),
            Some(s) => Some(span("frequency", s)?),
        };
        Ok(Some(GcSettings {
            max_unused,
            max_size,
            shared_max_unused,
            shared_max_size,
            projects_max_size,
            frequency,
        }))
    }
}

/// Takes a shared lifecycle lock outside `ws`'s build-dir so idle-project GC
/// cannot rename or remove the directory while this Cargo is using it.
///
/// Must be called before `layout::lock_checkout` and `Layout::new` so a new
/// checkout or profile cannot race with [`remove_project`].
pub fn lock_project_build_dir(ws: &Workspace<'_>) -> CargoResult<Option<FileLock>> {
    if features::is_fork_defaults_opt_out() || ws.root_maybe().is_embedded() {
        return Ok(None);
    }
    if ws.shared_build_dir_root().is_none() {
        return Ok(None);
    }
    let build_dir = ws.build_dir().into_path_unlocked();
    let Some(targets) = build_dir.parent() else {
        return Ok(None);
    };
    let Some(lock_name) = project_lock_name(&build_dir) else {
        return Ok(None);
    };
    paths::create_dir_all(targets)?;
    if flock::is_on_nfs_mount(targets) {
        return Ok(None);
    }
    let fs = Filesystem::new(targets.to_path_buf());
    let lock = super::locking::open_current_lock(|| {
        fs.open_ro_shared_create(&lock_name, ws.gctx(), "project build directory")
    })?;
    Ok(Some(lock))
}

/// Records `ws`'s canonical root in its build-dir so idle-project GC can tell
/// when every checkout sharing that build-dir has been removed. Never fails
/// the build.
pub fn record_workspace(ws: &Workspace<'_>) {
    if features::is_fork_defaults_opt_out() || ws.root_maybe().is_embedded() {
        return;
    }
    let Some(workspace_root) = ws.shared_build_dir_root() else {
        return;
    };
    let root = ws.build_dir().into_path_unlocked();
    if flock::is_on_nfs_mount(&root) {
        return;
    }
    let result = if ws.gctx().cli_unstable().fine_grain_locking {
        record_workspace_root(&root, workspace_root)
    } else {
        // Without fine-grain locking, no checkout lock file is created, so
        // orphan GC cannot prove every checkout sharing this build-dir is
        // tracked.
        record_workspace_entry(&root, UNTRACKED_WORKSPACE_MARKER.to_owned())
    };
    if let Err(e) = result {
        debug!(
            "build.gc failed to record workspace {} in {}: {e:#}",
            workspace_root.display(),
            root.display()
        );
    }
}

/// Runs after a successful build. Never fails the build: problems are
/// reported as warnings.
pub fn run(build_runner: &BuildRunner<'_, '_>, build_start: SystemTime) {
    if let Err(e) = run_inner(build_runner, build_start) {
        let _ = build_runner
            .bcx
            .gctx
            .shell()
            .warn(format!("failed to clean the build directory: {e:#}"));
    }
}

fn run_inner(build_runner: &BuildRunner<'_, '_>, build_start: SystemTime) -> CargoResult<()> {
    build_runner.lock_manager.release_gc_locks();
    let gctx = build_runner.bcx.gctx;
    if features::is_fork_defaults_opt_out() {
        return Ok(());
    }
    let Some(settings) = GcSettings::from_config(build_runner)? else {
        return Ok(());
    };

    let now = FileTime::now();
    let files = build_runner.files();
    let mut live = HashSet::default();
    for unit in build_runner.bcx.unit_graph.keys() {
        let dir = files.build_unit_dir(unit);
        if live.insert(dir.clone()) && dir.is_dir() {
            touch(&dir.join(LAST_USE_FILE), now)?;
        }
    }

    let root = build_runner.bcx.ws.build_dir().into_path_unlocked();
    collect_superseded(build_runner, &live)?;
    record_variants(build_runner)?;
    let live_bytes = live
        .iter()
        .filter(|d| d.starts_with(&root))
        .map(|d| cargo_util::du(d, &[]).unwrap_or(0))
        .sum();
    let largest_build = record_build_size(&root, live_bytes, settings.max_unused)?;

    let Some(frequency) = settings.frequency else {
        return Ok(());
    };
    let ws = build_runner.bcx.ws;
    // (dir, max-unused, max-size, max-unused of a superseded variant)
    let mut roots = vec![(root.clone(), settings.max_unused, settings.max_size, None)];
    let shared = files
        .layouts()
        .any(|l| l.shared_build_dir().is_some())
        .then(|| ws.shared_deps_dir())
        .flatten();
    if let Some(shared) = &shared {
        roots.push((
            shared.clone(),
            settings.shared_max_unused,
            settings.shared_max_size,
            Some(settings.max_unused),
        ));
    }

    let mut removed = Removed::default();
    for (dir, max_unused, max_size, superseded_max_unused) in roots {
        let marker = dir.join(LAST_GC_FILE);
        if age(mtime(&marker)) < frequency {
            continue;
        }
        let skipped_before = removed.skipped_in_use;
        removed.skipped_in_use = false;
        let over_budget = collect(
            &dir,
            &live,
            largest_build,
            FileTime::from_system_time(build_start),
            &GcSettings {
                max_unused,
                max_size,
                ..settings
            },
            superseded_max_unused,
            &mut removed,
        )?;
        let root_skipped = removed.skipped_in_use;
        removed.skipped_in_use |= skipped_before;
        if dir == root {
            collect_variants(&root, settings.shared_max_unused)?;
            let target_dir = ws.target_dir().into_path_unlocked();
            collect_orphan_outputs(&target_dir, settings.max_unused, &mut removed)?;
            if !root.starts_with(&target_dir) {
                collect_foreign_outputs(&target_dir, FOREIGN_OUTPUTS_MAX_UNUSED, &mut removed)?;
            }
        }
        // When this root is still over budget because concurrent builds held
        // locks on candidate units, backdate `.cargo-gc-last` so GC retries
        // after `RETRY_DELAY` instead of sleeping the full cooldown or
        // rescanning on every immediate command.
        if over_budget && root_skipped {
            let backdate = frequency.saturating_sub(RETRY_DELAY).as_secs() as i64;
            let retry_stamp = FileTime::from_unix_time(now.unix_seconds() - backdate, 0);
            touch(&marker, retry_stamp)?;
        } else {
            touch(&marker, now)?;
        }
        if Some(&dir) == shared.as_ref()
            && let Some(targets) = dir.parent()
        {
            collect_idle_projects(
                targets,
                &[root.as_path(), dir.as_path()],
                &settings,
                &mut removed,
            )?;
        }
    }

    if removed.count > 0 || removed.projects > 0 {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let mut what = Vec::new();
        if removed.count > 0 {
            what.push(format!(
                "{} stale build unit{}",
                removed.count,
                plural(removed.count)
            ));
        }
        if removed.projects > 0 {
            what.push(format!(
                "{} idle project{}",
                removed.projects,
                plural(removed.projects)
            ));
        }
        gctx.shell().status(
            "Cleaned",
            format!(
                "{}, {:.1} freed (build.gc)",
                what.join(" and "),
                HumanBytes(removed.bytes)
            ),
        )?;
    }
    Ok(())
}

/// Removes the records of unit variants (see `shared_units`), and the lock
/// files of claims on them, that no build has used for `max_unused`. Each is a
/// few hundred bytes, and losing a record while its units are in use rebuilds
/// them, so they are kept longer than units.
fn collect_variants(root: &Path, max_unused: Duration) -> CargoResult<()> {
    let Ok(entries) = fs::read_dir(root.join(VARIANTS_DIR)) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry?.path();
        if age(mtime(&path)) > max_unused {
            // Another Cargo may have removed it.
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

/// Removes the units the units of path packages in this build replace.
///
/// Units of path packages are keyed by the content of their files (see
/// `shared_units`), and every unit that depends on one by its hash, so an
/// edit puts the edited crate and everything that depends on it in new
/// directories. Each unit records its slot (its `-C metadata` and flags, which
/// edits do not change) and the checkouts that used it, so this removes the other units
/// in the same slot that no other checkout has used. Those of other worktrees
/// stay until they move on themselves, or the periodic collection ages them
/// out.
fn collect_superseded(
    build_runner: &BuildRunner<'_, '_>,
    live: &HashSet<PathBuf>,
) -> CargoResult<()> {
    let ws = build_runner.bcx.ws;
    let Some(checkout) = ws.shared_build_dir_root().map(shared_units::checkout_key) else {
        return Ok(());
    };
    let files = build_runner.files();
    let mut removed = Removed::default();
    let mut untrimmed_shared_dep = HashMap::default();
    for unit in build_runner.bcx.unit_graph.keys() {
        if unit.is_std || !unit.pkg.package_id().source_id().is_path() {
            continue;
        }
        let dir = files.build_unit_dir(unit);
        if !dir.is_dir() {
            continue;
        }
        // `RUSTFLAGS` change `unit_id` but not `-C metadata`: keep a unit per
        // set of flags, as Cargo does for other packages. Also distinguish
        // `CARGO_HOME` spellings whenever any transitive `shared-deps`
        // dependency leaves `trim-paths` off (including per-package overrides
        // such as `[profile.dev.package."*"] trim-paths = "none"`), because
        // those dependencies split `unit_id` (via `dep_unit_id_hashes`) per
        // spelling and deleting the other spelling's unit would remove
        // artifacts a concurrent same-checkout `cargo test` still needs for
        // `rustdoc --test`.
        let shared_deps_spelling =
            depends_on_untrimmed_shared_dep(build_runner, unit, &mut untrimmed_shared_dep)
                .then(|| ws.shared_deps_dir());
        let slot = crate::util::to_hex(crate::util::hash_u64((
            files.metadata(unit).c_metadata().to_string(),
            &unit.rustflags,
            &unit.rustdocflags,
            build_runner.bcx.extra_args_for(unit),
            shared_deps_spelling,
        )));
        if fs::read_to_string(dir.join(SLOT_FILE)).ok().as_deref() != Some(&slot) {
            paths::write(dir.join(SLOT_FILE), &slot)?;
        }
        let users_file = dir.join(USERS_FILE);
        let users = fs::read_to_string(&users_file).unwrap_or_default();
        if !users.lines().any(|u| u == checkout) {
            paths::append(&users_file, format!("{checkout}\n").as_bytes())?;
        }
        let Some(pkg_dir) = dir.parent() else {
            continue;
        };
        for sibling in read_dirs(pkg_dir)? {
            if live.contains(&sibling)
                || fs::read_to_string(sibling.join(SLOT_FILE)).ok().as_deref() != Some(&slot)
            {
                continue;
            }
            let users = fs::read_to_string(sibling.join(USERS_FILE)).unwrap_or_default();
            if users.lines().all(|u| u == checkout) {
                remove(&sibling, Some(pkg_dir), &mut removed)?;
            }
        }
    }
    debug!(
        "build.gc removed {} superseded units, {} bytes",
        removed.count, removed.bytes
    );
    if removed.count > 0 {
        for layout in files.layouts() {
            let incremental = layout.build_dir().incremental();
            collect_out_links(incremental.parent().expect("a profile's directory"));
        }
    }
    Ok(())
}

/// Whether `unit` transitively depends on a `shared-deps` unit whose
/// `trim-paths` profile setting is `none` (so its `unit_id` depends on the
/// `CARGO_HOME` path spelling).
fn depends_on_untrimmed_shared_dep(
    build_runner: &BuildRunner<'_, '_>,
    unit: &crate::compiler::Unit,
    cache: &mut HashMap<crate::compiler::Unit, bool>,
) -> bool {
    if let Some(&cached) = cache.get(unit) {
        return cached;
    }
    let files = build_runner.files();
    let result = build_runner.unit_deps(unit).iter().any(|dep| {
        (files.is_shared_unit(&dep.unit) && dep.unit.profile.trim_paths.is_none())
            || depends_on_untrimmed_shared_dep(build_runner, &dep.unit, cache)
    });
    cache.insert(unit.clone(), result);
    result
}

/// Writes [`VARIANT_FILE`] in every unit of this build that is in the shared
/// build-dir. `-C metadata` cannot serve: it hashes the dependencies too.
fn record_variants(build_runner: &BuildRunner<'_, '_>) -> CargoResult<()> {
    let Some(shared) = build_runner.bcx.ws.shared_deps_dir() else {
        return Ok(());
    };
    let files = build_runner.files();
    for unit in build_runner.bcx.unit_graph.keys() {
        let dir = files.build_unit_dir(unit);
        if !dir.starts_with(&shared) || !dir.is_dir() {
            continue;
        }
        // The settings and watched variables that give the unit a directory
        // of its own (see `compute_metadata`): units that differ in them
        // serve different workspaces and do not replace each other.
        let settings =
            fingerprint::unit_settings_hash(build_runner, unit, &files.unit_build_root(unit))?;
        let env = if unit.mode.is_run_custom_build() {
            fingerprint::script_env_hash(&files.fingerprint_file_path(unit, ""))
        } else {
            0
        };
        let variant = crate::util::to_hex(crate::util::hash_u64((
            unit.pkg.name().as_str(),
            unit.pkg.package_id().source_id().is_git(),
            &unit.target,
            &unit.mode,
            &unit.kind,
            &unit.features,
            &unit.profile,
            &unit.rustflags,
            build_runner.bcx.extra_args_for(unit),
            &build_runner.bcx.rustc().verbose_version,
            settings,
            env,
        )));
        let file = dir.join(VARIANT_FILE);
        if fs::read_to_string(&file).ok().as_deref() != Some(&variant) {
            paths::write(&file, &variant)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Removed {
    count: usize,
    /// Whole project build-dirs, see [`collect_idle_projects`].
    projects: usize,
    bytes: u64,
    /// Set when at least one candidate could not be removed because another
    /// Cargo held its lock.
    skipped_in_use: bool,
}

/// Something the collector may remove.
struct Candidate {
    path: PathBuf,
    last_use: FileTime,
    package: Option<PathBuf>,
}

impl Candidate {
    fn new(path: PathBuf, last_use: FileTime) -> Candidate {
        Candidate {
            path,
            last_use,
            package: None,
        }
    }
}

/// Collects one workspace's build-dir, all its targets and profiles together.
/// Returns `true` if the build-dir is still larger than `max_size` after
/// eviction.
fn collect(
    root: &Path,
    live: &HashSet<PathBuf>,
    largest_build: u64,
    build_start: FileTime,
    settings: &GcSettings,
    superseded_max_unused: Option<Duration>,
    removed: &mut Removed,
) -> CargoResult<bool> {
    let profiles = profile_dirs(root)?;
    let mut candidates = Vec::new();
    for profile in &profiles {
        for pkg in read_dirs(&profile.join("build"))? {
            if is_legacy_unit_dir(&pkg) {
                candidates.push(Candidate {
                    path: pkg.clone(),
                    last_use: mtime(&pkg),
                    package: Some(pkg.clone()),
                });
                continue;
            }
            let mut units = Vec::new();
            for unit in read_dirs(&pkg)? {
                let last_use =
                    mtime(&unit.join(LAST_USE_FILE)).max(mtime(&unit.join("fingerprint")));
                units.push((unit, last_use));
            }
            if let Some(max_unused) = superseded_max_unused {
                remove_superseded_variants(&mut units, Some(&pkg), live, max_unused, removed)?;
            }
            candidates.extend(
                units
                    .into_iter()
                    .filter(|(unit, _)| !live.contains(unit))
                    .map(|(unit, last_use)| Candidate {
                        path: unit,
                        last_use,
                        package: Some(pkg.clone()),
                    }),
            );
        }
        // rustc names these after the crate's `StableCrateId`, which Cargo does
        // not know, so they are aged by when rustc last wrote a session into
        // them. Anything written during this build belongs to it.
        let mut incremental = read_dirs(&profile.join("incremental"))?
            .into_iter()
            .map(|dir| {
                let last_use = newest_child_mtime(&dir);
                (dir, last_use)
            })
            .collect::<Vec<_>>();
        incremental.sort_by(|(a, a_use), (b, b_use)| {
            crate_name(a).cmp(crate_name(b)).then(b_use.cmp(a_use))
        });
        for (i, (dir, last_use)) in incremental.iter().enumerate() {
            let rank = incremental[..i]
                .iter()
                .filter(|(d, _)| crate_name(d) == crate_name(dir))
                .count();
            if rank >= KEEP_INCREMENTAL {
                remove(dir, None, removed)?;
            } else if *last_use < build_start {
                candidates.push(Candidate::new(dir.clone(), *last_use));
            }
        }
        for name in ["deps", ".fingerprint"] {
            let dir = profile.join(name);
            if dir.is_dir() {
                candidates.push(Candidate::new(dir.clone(), mtime(&dir)));
            }
        }
    }

    // `CARGO_TARGET_TMPDIR`: tests write there and nothing else cleans it.
    let tmp = root.join("tmp");
    tmp_candidates(&tmp, TMP_DEPTH, settings.max_unused, &mut candidates)?;

    candidates.sort_by_key(|c| c.last_use);
    let mut kept = Vec::with_capacity(candidates.len());
    for c in candidates {
        if age(c.last_use) > settings.max_unused {
            remove(&c.path, c.package.as_deref(), removed)?;
        } else {
            kept.push(c);
        }
    }

    let max_size = match settings.max_size {
        MaxSize::None => None,
        MaxSize::Bytes(n) => Some(n),
        MaxSize::Auto => Some(largest_build * 2),
    };
    let mut over_budget = false;
    if let Some(max_size) = max_size {
        let mut total = 0;
        for profile in &profiles {
            for name in ["build", "incremental", "deps", ".fingerprint"] {
                let dir = profile.join(name);
                if dir.is_dir() {
                    total += cargo_util::du(&dir, &[])?;
                }
            }
        }
        if tmp.is_dir() {
            total += cargo_util::du(&tmp, &[])?;
        }
        debug!(
            "build-dir {} is {total} bytes (limit {max_size})",
            root.display()
        );
        for c in kept {
            if total <= max_size {
                break;
            }
            total = total.saturating_sub(remove(&c.path, c.package.as_deref(), removed)?);
        }
        over_budget = total > max_size;
    }

    // Clean up orphaned per-unit GC lock files and drop empty package dirs.
    for profile in &profiles {
        collect_out_links(profile);
        for pkg in read_dirs(&profile.join("build"))? {
            cleanup_orphan_gc_locks(&pkg);
            drop_empty_package(&pkg)?;
        }
    }
    Ok(over_budget)
}

/// Removes orphaned per-unit `.<hash>.gc-lock` files (whose unit directory is
/// already gone) and stale package-level `.cargo-gc-lock` files when unlocked.
fn cleanup_orphan_gc_locks(pkg: &Path) {
    let Ok(entries) = fs::read_dir(pkg) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !is_gc_lock_file(&name) || name == GC_LOCK_FILE {
            continue;
        }
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let unit_name = name_str
            .strip_prefix('.')
            .and_then(|s| s.strip_suffix(".gc-lock"));
        if unit_name.is_some_and(|u| pkg.join(u).exists()) {
            continue;
        }
        let lock_path = entry.path();
        if let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            if flock::try_lock_exclusive(&file).is_ok()
                && super::locking::is_current_lock(&file, &lock_path)
                && unit_name.is_none_or(|u| !pkg.join(u).exists())
            {
                let _ = fs::remove_file(&lock_path);
            }
        }
    }
}

/// Removes `build/<pkg>/` and its lock when no unit is left in it and no
/// builder holds the lock. Another Cargo may remove or refill the package at
/// any moment: that is a reason to skip it, never to fail the run. A builder
/// waiting on the removed lock file locks the new one (see
/// `locking::open_current_lock`).
fn drop_empty_package(pkg: &Path) -> CargoResult<()> {
    let file = match fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(pkg.join(GC_LOCK_FILE))
    {
        Ok(file) => file,
        Err(e) => {
            debug!("build.gc skipping {}: {e}", pkg.display());
            return Ok(());
        }
    };
    drop_empty_package_with_file(pkg, file)
}

fn drop_empty_package_with_file(pkg: &Path, file: fs::File) -> CargoResult<()> {
    match flock::try_lock_exclusive(&file) {
        Ok(()) => {
            if !super::locking::is_current_lock(&file, &pkg.join(GC_LOCK_FILE)) {
                return Ok(());
            }
            if has_package_content(pkg).is_ok_and(|content| !content) {
                for result in [fs::remove_file(pkg.join(GC_LOCK_FILE)), fs::remove_dir(pkg)] {
                    if let Err(e) = result {
                        use std::io::ErrorKind::{DirectoryNotEmpty, NotFound};
                        if !matches!(e.kind(), NotFound | DirectoryNotEmpty) {
                            return Err(e.into());
                        }
                        debug!("build.gc skipping {}: {e}", pkg.display());
                        break;
                    }
                }
            }
            Ok(())
        }
        Err(fs::TryLockError::WouldBlock) => Ok(()),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// How deep [`tmp_candidates`] looks into `tmp/`. A test suite usually keeps
/// one directory per test a few levels down (Cargo's own:
/// `tmp/cit/testsuite/<module>/<test>`), and only some of them run again.
const TMP_DEPTH: usize = 4;

/// Adds the directories in `dir` that nothing was written to for
/// `max_unused`; looks into the others, `depth` levels at most. Files are
/// left alone: a directory holding only stale files goes as a whole.
fn tmp_candidates(
    dir: &Path,
    depth: usize,
    max_unused: Duration,
    candidates: &mut Vec<Candidate>,
) -> CargoResult<()> {
    for entry in read_dirs(dir)? {
        let last_use = newest_mtime_within(&entry, max_unused);
        if age(last_use) > max_unused {
            candidates.push(Candidate::new(entry, last_use));
        } else if depth > 1 {
            tmp_candidates(&entry, depth - 1, max_unused, candidates)?;
        }
    }
    Ok(())
}

/// Removes the units of one package (`build/<pkg>/`) that a newer unit of the
/// same variant ([`VARIANT_FILE`]) has replaced and that no build has used for
/// `max_unused`, and drops them from `units`.
fn remove_superseded_variants(
    units: &mut Vec<(PathBuf, FileTime)>,
    package: Option<&Path>,
    live: &HashSet<PathBuf>,
    max_unused: Duration,
    removed: &mut Removed,
) -> CargoResult<()> {
    if units.len() < 2 {
        return Ok(());
    }
    let mut newest: cargo_util::collections::HashMap<String, FileTime> = Default::default();
    let variants: Vec<Option<String>> = units
        .iter()
        .map(|(unit, last_use)| {
            let variant = fs::read_to_string(unit.join(VARIANT_FILE)).ok()?;
            let use_ = if live.contains(unit) {
                FileTime::now()
            } else {
                *last_use
            };
            let entry = newest.entry(variant.clone()).or_insert(use_);
            *entry = (*entry).max(use_);
            Some(variant)
        })
        .collect();
    let mut kept = Vec::with_capacity(units.len());
    for ((unit, last_use), variant) in units.drain(..).zip(variants) {
        let superseded = variant.is_some_and(|v| newest[&v] > last_use)
            && !live.contains(&unit)
            && age(last_use) > max_unused;
        if superseded && remove(&unit, package, removed)? > 0 {
            continue;
        }
        if unit.exists() {
            kept.push((unit, last_use));
        }
    }
    *units = kept;
    Ok(())
}

/// Removes the outputs Cargo linked into the target-dir
/// (`[<target>/]<profile>/[examples/]`) that no build unit holds any more and
/// that have not changed for `max_unused`, with their dep-info files.
///
/// Outputs are hard links to a unit's files, so one with a single link is all
/// that is left of a unit the collector removed. Where Cargo had to copy
/// instead (another file system), every output has a single link; a build
/// links those it still needs again.
fn collect_orphan_outputs(
    target_dir: &Path,
    max_unused: Duration,
    removed: &mut Removed,
) -> CargoResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        // A profile dir is where Cargo keeps its `.cargo-lock`.
        let mut profiles = Vec::new();
        for dir in read_dirs(target_dir)? {
            if dir.join(".cargo-lock").is_file() {
                profiles.push(dir);
            } else {
                profiles.extend(
                    read_dirs(&dir)?
                        .into_iter()
                        .filter(|d| d.join(".cargo-lock").is_file()),
                );
            }
        }
        for profile in profiles {
            for dir in [profile.clone(), profile.join("examples")] {
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if !meta.is_file()
                        || meta.nlink() != 1
                        || path.extension().is_some_and(|e| e == "d")
                        || age(FileTime::from_last_modification_time(&meta)) <= max_unused
                    {
                        continue;
                    }
                    // Only what Cargo put there: an output has its dep-info.
                    let Some(stem) = path.file_stem() else {
                        continue;
                    };
                    let dep_info = dir.join(stem).with_extension("d");
                    if !dep_info.is_file() {
                        continue;
                    }
                    debug!("build.gc removing orphan output {}", path.display());
                    paths::remove_file(&path)?;
                    removed.count += 1;
                    removed.bytes += meta.len();
                    let _ = fs::remove_file(&dep_info);
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (target_dir, max_unused, removed);
    Ok(())
}

/// Removes what a Cargo that builds in the target-dir itself (the rustup
/// proxy's, or this one with its defaults turned off) left in
/// `[<target>/]<profile>/`: `deps/`, `incremental/`, `build/` and
/// `.fingerprint/`. This Cargo keeps its build units in the build-dir and
/// only links outputs into the target-dir, so it never uses them. Only
/// directories nothing has written to for `max_unused` go.
fn collect_foreign_outputs(
    target_dir: &Path,
    max_unused: Duration,
    removed: &mut Removed,
) -> CargoResult<()> {
    let mut profiles = Vec::new();
    for dir in read_dirs(target_dir)? {
        if dir.join(".cargo-lock").is_file() {
            profiles.push(dir);
        } else {
            profiles.extend(
                read_dirs(&dir)?
                    .into_iter()
                    .filter(|d| d.join(".cargo-lock").is_file()),
            );
        }
    }
    for profile in profiles {
        for name in ["deps", "incremental", "build", ".fingerprint"] {
            let dir = profile.join(name);
            if !dir.is_dir() || age(newest_mtime_within(&dir, max_unused)) <= max_unused {
                continue;
            }
            let size = cargo_util::du(&dir, &[]).unwrap_or(0);
            debug!("build.gc removing foreign outputs {}", dir.display());
            paths::remove_dir_all(&dir)?;
            removed.count += 1;
            removed.bytes += size;
        }
    }
    Ok(())
}

/// Collects the build-dirs in `targets` (`{cargo-cache-home}/targets/`)
/// other than `keep`, see the module docs. Only directories Cargo created
/// (with a `CACHEDIR.TAG`) are considered, and a project a running build has
/// locked is never removed whole.
fn collect_idle_projects(
    targets: &Path,
    keep: &[&Path],
    settings: &GcSettings,
    removed: &mut Removed,
) -> CargoResult<()> {
    let mut projects = Vec::new();
    for dir in read_dirs(targets)? {
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // Left over from a removal that was interrupted.
        if name.starts_with('.') && name.contains(REMOVING_SUFFIX) {
            let _ = paths::remove_dir_all(&dir);
            continue;
        }
        if name.starts_with('.')
            || keep.iter().any(|k| *k == dir)
            || !dir.join("CACHEDIR.TAG").is_file()
        {
            continue;
        }
        let idle = age(last_project_use(&dir)?);
        if idle > settings.shared_max_unused {
            remove_project(
                targets,
                &dir,
                RemoveCondition::IdleOlderThan(settings.shared_max_unused),
                removed,
            )?;
            continue;
        }
        if idle > settings.max_unused {
            strip_idle_project(&dir, settings.max_unused, removed)?;
        }
        projects.push((dir, idle));
    }

    let MaxSize::Bytes(max_size) = settings.projects_max_size else {
        return Ok(());
    };
    let mut sized = projects
        .into_iter()
        .map(|(dir, idle)| {
            let size = project_size(&dir);
            let orphan = is_orphan_project(&dir);
            IdleProject {
                dir,
                idle,
                size,
                orphan,
            }
        })
        .collect::<Vec<_>>();
    // Orphan projects first (their source workspaces are gone), then least
    // recently built first.
    sized.sort_by(|a, b| b.orphan.cmp(&a.orphan).then_with(|| b.idle.cmp(&a.idle)));
    let total: u64 = sized.iter().map(|p| p.size).sum();
    let short_of_free = disk_space(targets)
        .map(|(free, size)| min_free_space(size).saturating_sub(free))
        .unwrap_or(0);
    debug!(
        "project build-dirs are {total} bytes (limit {max_size}), \
         disk short of {short_of_free} free bytes"
    );
    evict_projects(targets, sized, total, max_size, short_of_free, removed)
}

#[derive(Clone, Debug)]
struct IdleProject {
    dir: PathBuf,
    idle: Duration,
    size: u64,
    /// True when every recorded source workspace root is confirmed absent on disk.
    orphan: bool,
}

/// Re-checked inside [`remove_project`] after acquiring exclusive locks so a
/// project rebuilt between scanning and locking is never evicted.
#[derive(Clone, Copy, Debug)]
enum RemoveCondition {
    /// Remove regardless of age or workspace state (low disk space).
    Any,
    /// Remove only if the project is still unused for longer than this duration.
    IdleOlderThan(Duration),
    /// Remove only if the project is still an orphan or unused for longer than
    /// this duration.
    OrphanOrIdleOlderThan(Duration),
}

impl RemoveCondition {
    fn still_holds(self, dir: &Path) -> CargoResult<bool> {
        match self {
            RemoveCondition::Any => Ok(true),
            RemoveCondition::IdleOlderThan(limit) => Ok(age(last_project_use(dir)?) > limit),
            RemoveCondition::OrphanOrIdleOlderThan(limit) => {
                Ok(is_orphan_project(dir) || age(last_project_use(dir)?) > limit)
            }
        }
    }
}

/// Removes whole projects, `sized` ordered with orphan projects first and then
/// least recently built first, see [`collect_idle_projects`].
fn evict_projects(
    targets: &Path,
    sized: Vec<IdleProject>,
    mut total: u64,
    max_size: u64,
    short_of_free: u64,
    removed: &mut Removed,
) -> CargoResult<()> {
    // Over the limit: projects built recently stay, so that switching between
    // more projects than fit does not rebuild them over and over. Orphan
    // projects whose source workspaces are gone do not get this protection.
    let mut freed = 0;
    let mut left = Vec::with_capacity(sized.len());
    for project in sized {
        let condition = if project.orphan {
            RemoveCondition::OrphanOrIdleOlderThan(RECENT_PROJECT)
        } else {
            RemoveCondition::IdleOlderThan(RECENT_PROJECT)
        };
        if total > max_size
            && (project.orphan || project.idle > RECENT_PROJECT)
            && remove_project(targets, &project.dir, condition, removed)?
        {
            total = total.saturating_sub(project.size);
            freed += project.size;
        } else {
            left.push(project);
        }
    }
    // A nearly full disk fails every build: then any project not being built
    // goes, orphans first and then least recently built first.
    for project in left {
        if freed >= short_of_free {
            break;
        }
        if remove_project(targets, &project.dir, RemoveCondition::Any, removed)? {
            freed += project.size;
        }
    }
    Ok(())
}

/// The per-checkout lock filename matching `layout::lock_checkout`.
fn checkout_lock_name(workspace_root: &Path) -> String {
    format!(
        "{CHECKOUT_LOCK_PREFIX}{}",
        crate::util::hex::short_hash(&workspace_root)
    )
}

/// Name of the sibling project lifecycle lock file in `targets/` for `dir`.
fn project_lock_name(dir: &Path) -> Option<String> {
    let name = dir.file_name()?;
    Some(format!(
        "{PROJECT_LOCK_PREFIX}{}",
        crate::util::hex::short_hash(&name)
    ))
}

fn project_lock_path(targets: &Path, dir: &Path) -> Option<PathBuf> {
    Some(targets.join(project_lock_name(dir)?))
}

fn encode_workspace_entry(path: &Path) -> String {
    if !path.is_absolute() {
        return UNTRACKED_WORKSPACE_MARKER.to_owned();
    }
    if let Some(s) = path
        .to_str()
        .filter(|s| !s.is_empty() && !s.contains(['\n', '\r']))
    {
        return s.to_owned();
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        format!(
            "{UNIX_HEX_PREFIX}{}",
            hex::encode(path.as_os_str().as_bytes())
        )
    }
    #[cfg(not(unix))]
    {
        UNTRACKED_WORKSPACE_MARKER.to_owned()
    }
}

fn decode_workspace_entry(line: &str) -> Option<PathBuf> {
    if line.is_empty() || line == UNTRACKED_WORKSPACE_MARKER {
        return None;
    }
    #[cfg(unix)]
    if let Some(encoded) = line.strip_prefix(UNIX_HEX_PREFIX) {
        use std::os::unix::ffi::OsStrExt;
        let bytes = hex::decode(encoded).ok()?;
        if bytes.is_empty() {
            return None;
        }
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(&bytes));
        return path.is_absolute().then_some(path);
    }
    let path = Path::new(line);
    path.is_absolute().then(|| path.to_path_buf())
}

fn read_workspaces_file(path: &Path) -> CargoResult<Option<String>> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::from(e).context(format!("reading {}", path.display()))),
    }
}

fn has_workspace_entry(contents: &str, entry: &str) -> bool {
    contents
        .lines()
        .any(|line| line.trim_end_matches('\r') == entry)
}

/// Serializes writes to [`WORKSPACES_FILE`] in `root`.
fn lock_workspaces_file(root: &Path) -> CargoResult<fs::File> {
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(WORKSPACES_LOCK_FILE))?;
    flock::lock_exclusive(&lock_file)?;
    Ok(lock_file)
}

/// Records `workspace_root` in `root/.cargo-gc-workspaces` so idle-project GC
/// can tell when every checkout sharing this build-dir has been removed.
fn record_workspace_root(root: &Path, workspace_root: &Path) -> CargoResult<()> {
    let workspace_root = crate::util::try_canonicalize(workspace_root)
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    record_workspace_entry(root, encode_workspace_entry(&workspace_root))
}

fn record_workspace_entry(root: &Path, entry: String) -> CargoResult<()> {
    let path = root.join(WORKSPACES_FILE);

    if let Some(existing) = read_workspaces_file(&path)?
        && has_workspace_entry(&existing, &entry)
    {
        return Ok(());
    }

    let _lock = lock_workspaces_file(root)?;
    let existing = read_workspaces_file(&path)?.unwrap_or_default();
    if has_workspace_entry(&existing, &entry) {
        return Ok(());
    }

    let mut seen = HashSet::default();
    let mut workspaces = Vec::new();
    for line in existing.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || !seen.insert(line) {
            continue;
        }
        match decode_workspace_entry(line) {
            Some(p)
                if matches!(p.try_exists(), Ok(false))
                    && !root.join(checkout_lock_name(&p)).exists() =>
            {
                // Drop checkouts that are confirmed gone and have no checkout
                // lock left to account for, keeping the list small.
            }
            // Keep live checkouts, checkouts whose existence could not be
            // verified, gone checkouts whose lock file still sits in root,
            // and any untracked/unrecognized markers so protection is never lost.
            _ => workspaces.push(line.to_owned()),
        }
    }
    workspaces.push(entry);

    let mut contents = String::new();
    for ws in workspaces {
        contents.push_str(&ws);
        contents.push('\n');
    }
    paths::write_atomic(&path, contents)?;
    Ok(())
}

/// Whether every recorded workspace root for `dir` is confirmed absent on disk
/// and every `.cargo-checkout-lock-*` in `dir` is accounted for.
///
/// Returns `false` on NFS, when no workspace roots are recorded, when no
/// `.cargo-checkout-lock-*` file exists to confirm fine-grained checkout
/// tracking, when the record cannot be read or contains untracked/invalid
/// entries, when any checkout lock in `dir` does not match a recorded
/// workspace, when any recorded workspace still exists, or when checking
/// existence fails with an I/O error (such as permission denied).
fn is_orphan_project(dir: &Path) -> bool {
    if flock::is_on_nfs_mount(dir) {
        return false;
    }
    let Ok(contents) = fs::read_to_string(dir.join(WORKSPACES_FILE)) else {
        return false;
    };
    let mut recorded_locks = HashSet::default();
    for line in contents.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some(path) = decode_workspace_entry(line) else {
            return false;
        };
        match path.try_exists() {
            Ok(false) => {
                recorded_locks.insert(checkout_lock_name(&path));
            }
            Ok(true) | Err(_) => return false,
        }
    }
    if recorded_locks.is_empty() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut saw_checkout_lock = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        if name.starts_with(CHECKOUT_LOCK_PREFIX) {
            if !recorded_locks.contains(name) {
                return false;
            }
            saw_checkout_lock = true;
        }
    }
    saw_checkout_lock
}

/// The size of a project's build-dir, cached in [`SIZE_CACHE_FILE`]: a
/// project no build has used since it was measured has not grown, so the
/// projects of a machine with many of them are not walked every time.
fn project_size(dir: &Path) -> u64 {
    let cache = dir.join(SIZE_CACHE_FILE);
    // Without `.cargo-gc-sizes` the last use comes from the directories, which
    // writing the cache would change.
    let cacheable = dir.join(BUILD_SIZES_FILE).is_file();
    if cacheable
        && let Ok(last_use) = last_project_use(dir)
        && mtime(&cache) > last_use
        && let Some(size) = fs::read_to_string(&cache)
            .ok()
            .and_then(|s| s.trim().parse().ok())
    {
        return size;
    }
    let size = build_dir_size(dir);
    if cacheable {
        let _ = fs::write(&cache, size.to_string());
    }
    size
}

/// The free space a collection keeps on the disk of the build-dirs: 5% of
/// it, at most [`MAX_MIN_FREE_SPACE`].
fn min_free_space(disk_size: u64) -> u64 {
    (disk_size / 20).min(MAX_MIN_FREE_SPACE)
}

/// `(available, total)` bytes of the file system holding `path`.
#[cfg(unix)]
fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` is written on success.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `statvfs` succeeded.
    let stat = unsafe { stat.assume_init() };
    let block = stat.f_frsize as u64;
    Some((stat.f_bavail as u64 * block, stat.f_blocks as u64 * block))
}

#[cfg(windows)]
fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut available, mut total) = (0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated; the out pointers are valid or null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some((available, total))
}

#[cfg(not(any(unix, windows)))]
fn disk_space(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// Removes what only the next edit of an idle project would use: its
/// incremental dirs, and `tmp/` entries unused for `max_unused`. Its build
/// units stay, so building it again as it was rebuilds nothing.
fn strip_idle_project(dir: &Path, max_unused: Duration, removed: &mut Removed) -> CargoResult<()> {
    let before = removed.bytes;
    for profile in profile_dirs(dir)? {
        for incremental in read_dirs(&profile.join("incremental"))? {
            remove(&incremental, None, removed)?;
        }
    }
    let mut stale = Vec::new();
    tmp_candidates(&dir.join("tmp"), TMP_DEPTH, max_unused, &mut stale)?;
    for c in stale {
        remove(&c.path, c.package.as_deref(), removed)?;
    }
    if removed.bytes != before {
        let _ = fs::remove_file(dir.join(SIZE_CACHE_FILE));
    }
    Ok(())
}

const REMOVING_SUFFIX: &str = ".removing-";

/// When a build last used a project's build-dir. Every successful build
/// rewrites `.cargo-gc-sizes`, and only a build does: collecting the project
/// from another one changes the directories, not this file. Older build-dirs
/// only have `.cargo-gc-last` and the directories a build creates entries in.
fn last_project_use(dir: &Path) -> CargoResult<FileTime> {
    let sizes = dir.join(BUILD_SIZES_FILE);
    if sizes.is_file() {
        return Ok(mtime(&sizes).max(mtime(&dir.join(LAST_GC_FILE))));
    }
    let mut last = newest_child_mtime(dir);
    for profile in profile_dirs(dir)? {
        last = last.max(newest_child_mtime(&profile));
    }
    Ok(last)
}

/// Removes a whole project build-dir unless a build holds its external
/// project lifecycle lock (`<targets>/.cargo-project-lock-*`), one of its
/// `<profile>/.cargo-build-lock` files, its `.cargo-checkout-lock-*`, or its
/// `.cargo-gc-workspaces.lock`. It is first renamed away while the external
/// lifecycle lock is held exclusively so a concurrent build cannot enter `dir`
/// mid-removal and instead gets a fresh directory afterwards.
fn remove_project(
    targets: &Path,
    dir: &Path,
    condition: RemoveCondition,
    removed: &mut Removed,
) -> CargoResult<bool> {
    if !dir.exists() {
        return Ok(false);
    }
    let project_lock = if !flock::is_on_nfs_mount(targets)
        && let Some(lock_path) = project_lock_path(targets, dir)
    {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        match flock::try_lock_exclusive(&file) {
            Ok(()) => {
                if !super::locking::is_current_lock(&file, &lock_path) {
                    return Ok(false);
                }
                Some((lock_path, file))
            }
            Err(fs::TryLockError::WouldBlock) => {
                debug!("build.gc skipping {}: project lock in use", dir.display());
                return Ok(false);
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    } else {
        None
    };

    let mut inner_locks = Vec::new();
    let mut lock_files = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // An earlier pass, or another Cargo, already removed it.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            if let Some((ref lock_path, _)) = project_lock {
                let _ = fs::remove_file(lock_path);
            }
            return Ok(false);
        }
        Err(e) => return Err(anyhow::Error::from(e).context(format!("reading {}", dir.display()))),
    };
    for entry in entries {
        let path = entry?.path();
        let is_lock = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(CHECKOUT_LOCK_PREFIX) || n == WORKSPACES_LOCK_FILE);
        if is_lock {
            lock_files.push(path);
        }
    }
    for profile in profile_dirs(dir)? {
        lock_files.push(profile.join(".cargo-build-lock"));
    }
    for path in lock_files {
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        match flock::try_lock_exclusive(&file) {
            Ok(()) => inner_locks.push(file),
            Err(fs::TryLockError::WouldBlock) => {
                debug!("build.gc skipping {}: in use", dir.display());
                return Ok(false);
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    if !condition.still_holds(dir)? {
        debug!("build.gc skipping {}: no longer eligible", dir.display());
        return Ok(false);
    }
    let size = build_dir_size(dir);
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let trash = targets.join(format!(".{name}{REMOVING_SUFFIX}{}", std::process::id()));
    debug!("build.gc removing idle project {}", dir.display());
    // Windows refuses to rename a directory while handles inside it are open;
    // keep the external project lifecycle lock held across the rename.
    #[cfg(windows)]
    inner_locks.clear();
    if let Err(e) = fs::rename(dir, &trash) {
        debug!("build.gc skipping {}: {e}", dir.display());
        return Ok(false);
    }
    // Keep the external empty lock file in place on Windows so concurrent
    // builders never hit ERROR_ACCESS_DENIED on a delete-pending file.
    #[cfg(unix)]
    if let Some((ref lock_path, _)) = project_lock {
        let _ = fs::remove_file(lock_path);
    }
    drop(inner_locks);
    drop(project_lock);
    paths::remove_dir_all(&trash)?;
    removed.projects += 1;
    removed.bytes += size;
    Ok(true)
}

/// Records what this build used and returns the largest build recorded
/// within `window`, this one included.
fn record_build_size(root: &Path, bytes: u64, window: Duration) -> CargoResult<u64> {
    let path = root.join(BUILD_SIZES_FILE);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    let mut sizes = fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (time, bytes) = line.split_once(' ')?;
            Some((time.parse::<u64>().ok()?, bytes.parse::<u64>().ok()?))
        })
        .filter(|(time, _)| now.saturating_sub(*time) <= window.as_secs())
        .collect::<Vec<_>>();
    sizes.push((now, bytes));
    let contents = sizes
        .iter()
        .map(|(time, bytes)| format!("{time} {bytes}\n"))
        .collect::<String>();
    paths::write(&path, contents)?;
    Ok(sizes.iter().map(|(_, bytes)| *bytes).max().unwrap_or(0))
}

/// The `[<target>]/<profile>/` directories of a build-dir.
fn profile_dirs(root: &Path) -> CargoResult<Vec<PathBuf>> {
    let is_profile = |dir: &Path| {
        ["build", "incremental", "deps", ".fingerprint"]
            .iter()
            .any(|name| dir.join(name).is_dir())
    };
    let mut profiles = Vec::new();
    for dir in read_dirs(root)? {
        if dir == root.join("tmp") {
            continue;
        }
        if is_profile(&dir) {
            profiles.push(dir);
        } else {
            profiles.extend(read_dirs(&dir)?.into_iter().filter(|d| is_profile(d)));
        }
    }
    Ok(profiles)
}

/// Removes a directory, returning the bytes freed. Skips build units another
/// Cargo holds the lock of, and incremental dirs whose session a running
/// rustc has locked (`s-*.lock`).
fn remove(path: &Path, package: Option<&Path>, removed: &mut Removed) -> CargoResult<u64> {
    let lock_info = if let Some(pkg) = package {
        let lock_path = if pkg == path {
            pkg.join(GC_LOCK_FILE)
        } else {
            let Some(p) = unit_gc_lock_path(pkg, path) else {
                return Ok(0);
            };
            p
        };
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path);
        let file = match file {
            Ok(file) => file,
            // Another Cargo removed the empty package.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        Some((lock_path, file))
    } else {
        None
    };
    remove_with_file(path, package, removed, lock_info)
}

fn remove_with_file(
    path: &Path,
    package: Option<&Path>,
    removed: &mut Removed,
    lock_info: Option<(PathBuf, fs::File)>,
) -> CargoResult<u64> {
    let is_package = package == Some(path);
    let _gc_lock = if let Some((lock_path, file)) = lock_info {
        match flock::try_lock_exclusive(&file) {
            Ok(()) => {
                if !super::locking::is_current_lock(&file, &lock_path) {
                    removed.skipped_in_use = true;
                    return Ok(0);
                }
                Some((lock_path, file))
            }
            Err(fs::TryLockError::WouldBlock) => {
                removed.skipped_in_use = true;
                return Ok(0);
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    } else {
        None
    };
    // A builder may have added new-layout units since collection began.
    if is_package && !is_legacy_unit_dir(path) {
        return Ok(0);
    }
    let mut lock_files = vec![path.join(".lock")];
    if let Ok(entries) = fs::read_dir(path) {
        lock_files.extend(
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "lock")),
        );
    }
    // Held until the directory is gone.
    let mut _locks = Vec::new();
    for lock_file in lock_files {
        let Ok(file) = fs::File::open(&lock_file) else {
            continue;
        };
        match flock::try_lock_exclusive(&file) {
            Ok(()) => _locks.push(file),
            Err(fs::TryLockError::WouldBlock) => {
                debug!("build.gc skipping {}: in use", path.display());
                removed.skipped_in_use = true;
                return Ok(0);
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    let size = cargo_util::du(path, &[]).unwrap_or(0);
    debug!("build.gc removing {}", path.display());
    if is_package {
        // Keep GC lock files' inodes stable for builders waiting on them.
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if !is_gc_lock_file(&entry.file_name()) {
                if entry.file_type()?.is_dir() {
                    paths::remove_dir_all(&entry.path())?;
                } else {
                    paths::remove_file(&entry.path())?;
                }
            }
        }
    } else {
        paths::remove_dir_all(path)?;
        if let Some((ref lock_path, _)) = _gc_lock {
            let _ = fs::remove_file(lock_path);
        }
    }
    if size > 0 {
        removed.count += 1;
        removed.bytes += size;
    }
    Ok(size)
}

/// Removes `--out-dir` links whose unit directory is gone, with their lock
/// files, and hard links to libraries of units that are gone. Runs after the
/// units were removed, as these links would keep their space in use.
fn collect_out_links(profile: &Path) {
    let Ok(entries) = fs::read_dir(profile.join(OUT_LINKS_DIR)) else {
        return;
    };
    let entries = entries.flatten().map(|e| e.path()).collect::<Vec<_>>();
    let is_deps = |p: &&PathBuf| p.extension().is_some_and(|e| e == "deps");
    // The links last: their lock files go with them.
    let deps = entries
        .iter()
        .filter(is_deps)
        .map(|dir| (dir, shared_units::collect_dep_links(dir)));
    let links = entries
        .iter()
        .filter(|p| p.is_symlink() && !p.exists())
        .map(|link| (link, shared_units::collect_out_dir_link(link)));
    for (path, result) in deps.chain(links) {
        if let Err(e) = result {
            debug!("build.gc failed to collect {}: {e:#}", path.display());
        }
    }
}

/// The size of a build-dir, without the hard links in [`OUT_LINKS_DIR`].
fn build_dir_size(dir: &Path) -> u64 {
    cargo_util::du(dir, &[&format!("!{OUT_LINKS_DIR}")]).unwrap_or(0)
}

/// The crate name of an `incremental/<crate>-<id>` directory.
fn crate_name(dir: &Path) -> &str {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.rsplit_once('-').map_or(name, |(krate, _)| krate)
}

fn has_package_content(dir: &Path) -> CargoResult<bool> {
    for entry in fs::read_dir(dir)? {
        if !is_gc_lock_file(&entry?.file_name()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `dir` is an old-layout `build/<pkg>-<16 hex digits>` directory.
fn is_legacy_unit_dir(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    match name.rsplit_once('-') {
        Some((_, hash)) => {
            has_package_content(dir).unwrap_or(true)
                && hash.len() == 16
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && !fs::read_dir(dir).is_ok_and(|entries| {
                    entries.flatten().any(|entry| {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        name.len() == 16
                            && name.bytes().all(|b| b.is_ascii_hexdigit())
                            && entry.path().is_dir()
                    })
                })
        }
        None => false,
    }
}

fn read_dirs(dir: &Path) -> CargoResult<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(anyhow::Error::from(e).context(format!("reading {}", dir.display()))),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// Modification time, or the epoch if the path does not exist.
fn mtime(path: &Path) -> FileTime {
    fs::metadata(path)
        .map(|m| FileTime::from_last_modification_time(&m))
        .unwrap_or_else(|_| FileTime::zero())
}

fn newest_child_mtime(dir: &Path) -> FileTime {
    let mut newest = mtime(dir);
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            newest = newest.max(mtime(&entry.path()));
        }
    }
    newest
}

/// The newest modification time of `dir` and everything in it, stopping as
/// soon as anything is newer than `max_age`: that is all the caller needs.
fn newest_mtime_within(dir: &Path, max_age: Duration) -> FileTime {
    let mut newest = mtime(dir);
    for entry in walkdir::WalkDir::new(dir).into_iter().flatten() {
        if let Ok(meta) = entry.metadata() {
            newest = newest.max(FileTime::from_last_modification_time(&meta));
        }
        if age(newest) <= max_age {
            break;
        }
    }
    newest
}

fn age(time: FileTime) -> Duration {
    let then = SystemTime::UNIX_EPOCH + Duration::from_secs(time.unix_seconds().max(0) as u64);
    SystemTime::now()
        .duration_since(then)
        .unwrap_or(Duration::ZERO)
}

fn touch(path: &Path, time: FileTime) -> CargoResult<()> {
    if !path.exists() {
        paths::write(path, b"")?;
    }
    filetime::set_file_mtime(path, time)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn stale_gc_files(name: &str) -> (PathBuf, fs::File, fs::File) {
        let pkg = std::env::temp_dir().join(format!("gc-stale-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&pkg);
        fs::create_dir_all(&pkg).unwrap();
        let open = || {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(pkg.join(GC_LOCK_FILE))
                .unwrap()
        };
        let stale = open();
        fs::remove_file(pkg.join(GC_LOCK_FILE)).unwrap();
        fs::remove_dir(&pkg).unwrap();
        fs::create_dir_all(&pkg).unwrap();
        let builder = open();
        flock::lock_shared(&builder).unwrap();
        (pkg, stale, builder)
    }

    #[cfg(unix)]
    fn assert_builder_lock_remains(pkg: &Path, builder: &fs::File) {
        use std::os::unix::fs::MetadataExt;
        let held = builder.metadata().unwrap();
        let current = fs::metadata(pkg.join(GC_LOCK_FILE)).expect("builder lock must remain");
        assert_eq!((held.dev(), held.ino()), (current.dev(), current.ino()));
    }

    #[test]
    #[cfg(unix)]
    fn stale_gc_cannot_drop_empty_package() {
        let (pkg, stale, builder) = stale_gc_files("empty");
        drop_empty_package_with_file(&pkg, stale).unwrap();
        assert_builder_lock_remains(&pkg, &builder);
        let unit = pkg.join("0123456789abcdef");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("output"), "queued").unwrap();
        let unit_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(unit_gc_lock_path(&pkg, &unit).unwrap())
            .unwrap();
        flock::lock_shared(&unit_lock).unwrap();
        let mut removed = Removed::default();
        assert_eq!(remove(&unit, Some(&pkg), &mut removed).unwrap(), 0);
        assert!(unit.join("output").exists());
        assert!(removed.skipped_in_use);
        drop(unit_lock);
        drop(builder);
        fs::remove_dir_all(pkg).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn stale_gc_cannot_remove_builder_unit() {
        let pkg = std::env::temp_dir().join(format!("gc-stale-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&pkg);
        fs::create_dir_all(&pkg).unwrap();
        let unit = pkg.join("0123456789abcdef");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("output"), "queued").unwrap();
        let lock_path = unit_gc_lock_path(&pkg, &unit).unwrap();
        let open = || {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap()
        };
        let stale = open();
        fs::remove_file(&lock_path).unwrap();
        let builder = open();
        flock::lock_shared(&builder).unwrap();
        let mut removed = Removed::default();
        assert_eq!(
            remove_with_file(
                &unit,
                Some(&pkg),
                &mut removed,
                Some((lock_path.clone(), stale))
            )
            .unwrap(),
            0
        );
        assert!(unit.join("output").exists());
        assert!(removed.skipped_in_use);
        drop(builder);
        fs::remove_dir_all(pkg).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn gc_removes_stale_sibling_while_another_unit_is_locked() {
        let tmp = std::env::temp_dir().join(format!("gc-sibling-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let pkg = tmp.join("debug/build/foo");
        let active = pkg.join("aaaaaaaaaaaaaaaa");
        let stale = pkg.join("bbbbbbbbbbbbbbbb");
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&stale).unwrap();
        fs::write(active.join("output"), "active-payload").unwrap();
        fs::write(stale.join("output"), "stale-payload").unwrap();
        let active_lock_path = unit_gc_lock_path(&pkg, &active).unwrap();
        let active_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&active_lock_path)
            .unwrap();
        flock::lock_shared(&active_lock).unwrap();

        let settings = GcSettings {
            max_unused: Duration::ZERO,
            max_size: MaxSize::Bytes(0),
            ..GcSettings::default()
        };
        let mut removed = Removed::default();
        let over_budget = collect(
            &tmp,
            &HashSet::default(),
            0,
            FileTime::now(),
            &settings,
            None,
            &mut removed,
        )
        .unwrap();

        // Active unit stays protected while stale sibling in the same package is reclaimed.
        assert!(active.join("output").is_file());
        assert!(!stale.exists());
        assert!(over_budget);
        assert!(removed.skipped_in_use);
        assert!(removed.count >= 1);

        drop(active_lock);
        let mut removed2 = Removed::default();
        let over_budget2 = collect(
            &tmp,
            &HashSet::default(),
            0,
            FileTime::now(),
            &settings,
            None,
            &mut removed2,
        )
        .unwrap();
        assert!(!active.exists());
        assert!(!pkg.exists());
        assert!(!over_budget2);
        assert!(!removed2.skipped_in_use);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn legacy_unit_dirs() {
        assert!(is_legacy_unit_dir(Path::new(
            "build/nsh-core-0123456789abcdef"
        )));
        assert!(is_legacy_unit_dir(Path::new(
            "build/serde-abcdef0123456789"
        )));
        assert!(!is_legacy_unit_dir(Path::new("build/nsh-core")));
        assert!(!is_legacy_unit_dir(Path::new("build/serde")));
        assert!(!is_legacy_unit_dir(Path::new("build/foo-0123")));
    }

    #[test]
    fn a_package_with_only_its_lock_is_not_a_legacy_unit() {
        let tmp =
            std::env::temp_dir().join(format!("build-dir-gc-lock-only-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let pkg = tmp.join("debug/build/x-0123456789abcdef");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join(GC_LOCK_FILE), "").unwrap();
        assert!(!has_package_content(&pkg).unwrap());
        assert!(!is_legacy_unit_dir(&pkg));
        let mut removed = Removed::default();
        assert_eq!(remove(&pkg, Some(&pkg), &mut removed).unwrap(), 0);
        assert_eq!(removed.count, 0);
        assert_eq!(removed.bytes, 0);
        assert!(pkg.join(GC_LOCK_FILE).exists());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn removing_zero_bytes_is_not_counted() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-zero-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let legacy = tmp.join("debug/build/old-0123456789abcdef");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("output"), "").unwrap();
        let mut removed = Removed::default();
        assert_eq!(remove(&legacy, Some(&legacy), &mut removed).unwrap(), 0);
        assert!(!legacy.join("output").exists());
        assert_eq!(removed.count, 0);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn dropping_a_vanished_package_is_not_an_error() {
        let tmp =
            std::env::temp_dir().join(format!("build-dir-gc-vanished-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let pkg = tmp.join("debug/build/gone");
        fs::create_dir_all(&tmp).unwrap();
        drop_empty_package(&pkg).unwrap();
        let mut removed = Removed::default();
        assert_eq!(remove(&pkg, Some(&pkg), &mut removed).unwrap(), 0);
        assert!(!pkg.exists());
        fs::create_dir_all(&pkg).unwrap();
        drop_empty_package(&pkg).unwrap();
        assert!(!pkg.exists());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn gc_preserves_packages_with_legacy_names() {
        for name in ["hold-0123456789abcdef", "build"] {
            let tmp =
                std::env::temp_dir().join(format!("build-dir-gc-name-{}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp);
            let pkg = tmp.join("debug/build").join(name);
            let unit = pkg.join("fedcba9876543210");
            fs::create_dir_all(unit.join("fingerprint")).unwrap();
            fs::write(unit.join("fingerprint/invoked.timestamp"), "queued").unwrap();
            let lock = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(unit_gc_lock_path(&pkg, &unit).unwrap())
                .unwrap();
            flock::lock_shared(&lock).unwrap();
            let settings = GcSettings {
                max_unused: Duration::ZERO,
                max_size: MaxSize::Bytes(0),
                ..GcSettings::default()
            };
            let mut removed = Removed::default();
            let collect = |live: &HashSet<PathBuf>, removed: &mut Removed| {
                collect(&tmp, live, 0, FileTime::now(), &settings, None, removed).unwrap();
            };
            collect(&HashSet::default(), &mut removed);
            assert!(unit.join("fingerprint/invoked.timestamp").is_file());
            // Even a package-level candidate must respect the guard.
            remove(&pkg, Some(&pkg), &mut removed).unwrap();
            assert!(unit.is_dir());
            drop(lock);
            remove(&pkg, Some(&pkg), &mut removed).unwrap();
            assert!(unit.is_dir());
            collect(&HashSet::from_iter([unit.clone()]), &mut removed);
            assert!(unit.is_dir());
            collect(&HashSet::default(), &mut removed);
            assert!(!unit.exists());
            assert!(!pkg.exists());

            let legacy = tmp.join("debug/build/old-0123456789abcdef");
            fs::create_dir_all(legacy.join("out")).unwrap();
            fs::write(legacy.join("output"), "old").unwrap();
            collect(&HashSet::default(), &mut removed);
            assert!(!legacy.join("out").exists());
            assert!(!legacy.join("output").exists());
            assert!(!legacy.exists());
            fs::remove_dir_all(tmp).unwrap();
        }
    }

    #[test]
    fn repeated_gc_removes_empty_packages() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-repeat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        for name in ["plain", "x-0123456789abcdef"] {
            let pkg = tmp.join("debug/build").join(name);
            fs::create_dir_all(pkg.join("fedcba9876543210")).unwrap();
            fs::write(pkg.join("fedcba9876543210/output"), "old").unwrap();
        }
        let legacy = tmp.join("debug/build/old-0123456789abcdef");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("output"), "old").unwrap();
        let settings = GcSettings {
            max_unused: Duration::ZERO,
            max_size: MaxSize::None,
            ..GcSettings::default()
        };
        for run in 0..3 {
            let mut removed = Removed::default();
            collect(
                &tmp,
                &HashSet::default(),
                0,
                FileTime::now(),
                &settings,
                None,
                &mut removed,
            )
            .unwrap();
            if run > 0 {
                assert_eq!(removed.count, 0);
            }
        }
        assert!(read_dirs(&tmp.join("debug/build")).unwrap().is_empty());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn tmp_build_paths_have_no_package_lock() {
        for idle in [false, true] {
            let tmp = std::env::temp_dir().join(format!(
                "build-dir-gc-tmp-build-{}-{idle}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&tmp);
            let data = tmp.join("tmp/x/build/data");
            fs::create_dir_all(&data).unwrap();
            fs::write(data.join("output"), "old").unwrap();
            for path in [&data, &data.join("output")] {
                filetime::set_file_mtime(path, days_ago(3)).unwrap();
            }
            let mut removed = Removed::default();
            if idle {
                strip_idle_project(&tmp, Duration::from_secs(24 * 3600), &mut removed).unwrap();
            } else {
                let settings = GcSettings {
                    max_size: MaxSize::None,
                    ..GcSettings::default()
                };
                collect(
                    &tmp,
                    &HashSet::default(),
                    0,
                    FileTime::now(),
                    &settings,
                    None,
                    &mut removed,
                )
                .unwrap();
            }
            assert!(!tmp.join("tmp/x/build").join(GC_LOCK_FILE).exists());
            assert!(!data.exists());
            fs::remove_dir_all(tmp).unwrap();
        }
    }

    #[test]
    fn profile_dirs_of_a_build_dir() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-{}", std::process::id()));
        for dir in [
            "debug/build",
            "release/incremental",
            "aarch64-apple-ios/debug/build",
            "tmp",
        ] {
            fs::create_dir_all(tmp.join(dir)).unwrap();
        }
        let mut found = profile_dirs(&tmp).unwrap();
        found.sort();
        let _ = fs::remove_dir_all(&tmp);
        let rel: Vec<_> = found
            .iter()
            .map(|p| p.strip_prefix(&tmp).unwrap())
            .collect();
        assert_eq!(
            rel,
            [
                Path::new("aarch64-apple-ios/debug"),
                Path::new("debug"),
                Path::new("release")
            ]
        );
    }

    #[test]
    fn idle_projects() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let old = FileTime::from_unix_time(FileTime::now().unix_seconds() - 8 * 24 * 3600, 0);
        let project = |name: &str, time: FileTime| {
            let dir = tmp.join(name);
            fs::create_dir_all(dir.join("debug/build/foo/0123456789abcdef")).unwrap();
            for file in ["CACHEDIR.TAG", "debug/.cargo-build-lock"] {
                fs::write(dir.join(file), "").unwrap();
                filetime::set_file_mtime(dir.join(file), time).unwrap();
            }
            for d in [
                "debug/build/foo/0123456789abcdef",
                "debug/build/foo",
                "debug/build",
                "debug",
                "",
            ] {
                filetime::set_file_mtime(dir.join(d), time).unwrap();
            }
            dir
        };
        let idle = project("idle-1", old);
        let recent = project("recent-1", FileTime::now());
        let current = project("current-1", old);
        let locked = project("locked-1", old);
        let checkout_locked = project("checkout-locked-1", old);
        let checkout_lock_file = checkout_locked.join(".cargo-checkout-lock-0123456789abcdef");
        fs::write(&checkout_lock_file, "").unwrap();
        filetime::set_file_mtime(&checkout_lock_file, old).unwrap();
        filetime::set_file_mtime(&checkout_locked, old).unwrap();
        let not_cargo = project("other", old);
        fs::remove_file(not_cargo.join("CACHEDIR.TAG")).unwrap();
        filetime::set_file_mtime(&not_cargo, old).unwrap();
        let interrupted = tmp.join(".gone-1.removing-1");
        fs::create_dir_all(&interrupted).unwrap();
        let lock = fs::File::open(locked.join("debug/.cargo-build-lock")).unwrap();
        flock::lock_shared(&lock).unwrap();
        let checkout_lock = fs::File::open(&checkout_lock_file).unwrap();
        flock::lock_shared(&checkout_lock).unwrap();

        let mut removed = Removed::default();
        let settings = GcSettings {
            projects_max_size: MaxSize::None,
            ..GcSettings::default()
        };
        collect_idle_projects(&tmp, &[current.as_path()], &settings, &mut removed).unwrap();
        drop(lock);
        drop(checkout_lock);
        let left = |d: &Path| d.exists();
        let result = (
            left(&idle),
            left(&recent),
            left(&current),
            left(&locked),
            left(&checkout_locked),
            left(&not_cargo),
            left(&interrupted),
            removed.projects,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, true, true, true, true, true, false, 1));
    }

    /// A project build-dir last built `days` ago, with a unit and an
    /// incremental dir of `bytes` each.
    fn built_project(tmp: &Path, name: &str, days: i64, bytes: usize) -> PathBuf {
        let dir = tmp.join(name);
        let unit = dir.join("debug/build/foo/0123456789abcdef");
        let inc = dir.join("debug/incremental/foo-1abc/s-1");
        fs::create_dir_all(&unit).unwrap();
        fs::create_dir_all(&inc).unwrap();
        fs::write(unit.join("libfoo.rlib"), vec![0u8; bytes]).unwrap();
        fs::write(inc.join("0.o"), vec![0u8; bytes]).unwrap();
        fs::write(dir.join("CACHEDIR.TAG"), "").unwrap();
        fs::write(dir.join(BUILD_SIZES_FILE), "").unwrap();
        filetime::set_file_mtime(dir.join(BUILD_SIZES_FILE), days_ago(days)).unwrap();
        dir
    }

    #[test]
    fn idle_projects_lose_incremental_dirs() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-strip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let active = built_project(&tmp, "active-1", 0, 10);
        let idle = built_project(&tmp, "idle-1", 2, 10);

        let mut removed = Removed::default();
        let settings = GcSettings {
            projects_max_size: MaxSize::None,
            ..GcSettings::default()
        };
        collect_idle_projects(&tmp, &[], &settings, &mut removed).unwrap();
        let result = (
            active.join("debug/incremental/foo-1abc").exists(),
            idle.join("debug/incremental/foo-1abc").exists(),
            idle.join("debug/build/foo/0123456789abcdef").exists(),
            // Stripping is not a use: it still ages out in a week.
            age(last_project_use(&idle).unwrap()) > Duration::from_secs(24 * 3600),
            removed.projects,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, false, true, true, 0));
    }

    #[test]
    fn projects_fit_their_limit() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-total-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let size = 64 * 1024;
        let newest = built_project(&tmp, "newest-1", 0, size);
        let middle = built_project(&tmp, "middle-1", 0, size);
        let oldest = built_project(&tmp, "oldest-1", 0, size);
        filetime::set_file_mtime(newest.join(BUILD_SIZES_FILE), hours_ago(7)).unwrap();
        filetime::set_file_mtime(middle.join(BUILD_SIZES_FILE), hours_ago(8)).unwrap();
        filetime::set_file_mtime(oldest.join(BUILD_SIZES_FILE), hours_ago(9)).unwrap();
        let current = built_project(&tmp, "current-1", 5, size);

        let mut removed = Removed::default();
        let settings = GcSettings {
            // Room for two of the three others.
            projects_max_size: MaxSize::Bytes(5 * size as u64),
            ..GcSettings::default()
        };
        collect_idle_projects(&tmp, &[current.as_path()], &settings, &mut removed).unwrap();
        let result = (
            newest.exists(),
            middle.exists(),
            oldest.exists(),
            current.exists(),
            removed.projects,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (true, true, false, true, 1));
    }

    fn hours_ago(hours: i64) -> FileTime {
        FileTime::from_unix_time(FileTime::now().unix_seconds() - hours * 3600, 0)
    }

    #[test]
    fn recent_projects_stay_unless_the_disk_is_full() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-evict-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let projects = [("old-1", 9), ("recent-1", 2), ("newest-1", 1)].map(|(name, hours)| {
            let dir = built_project(&tmp, name, 0, 1);
            filetime::set_file_mtime(dir.join(BUILD_SIZES_FILE), hours_ago(hours as i64)).unwrap();
            IdleProject {
                dir,
                idle: Duration::from_secs(hours * 3600),
                size: 100,
                orphan: false,
            }
        });
        let left =
            |projects: &[IdleProject]| projects.iter().map(|p| p.dir.exists()).collect::<Vec<_>>();

        // Over the limit: only the project not built recently goes.
        let mut removed = Removed::default();
        evict_projects(&tmp, projects.to_vec(), 300, 50, 0, &mut removed).unwrap();
        let over_limit = (left(&projects), removed.projects);

        // Short of free space: recent ones go too, oldest first, until enough.
        evict_projects(&tmp, projects.to_vec(), 200, u64::MAX, 150, &mut removed).unwrap();
        let disk_full = (left(&projects), removed.projects);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(over_limit, (vec![false, true, true], 1));
        assert_eq!(disk_full, (vec![false, false, false], 3));
    }

    /// Simulates a fine-grain-locked build of `ws` into `dir`: creates its
    /// checkout lock file and records its canonical root in `.cargo-gc-workspaces`.
    fn track_workspace(dir: &Path, ws: &Path) {
        let canon = crate::util::try_canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf());
        fs::write(dir.join(checkout_lock_name(&canon)), "").unwrap();
        record_workspace_root(dir, ws).unwrap();
    }

    #[test]
    fn recent_orphan_projects_bypass_six_hour_protection() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = tmp.path().join("targets");
        let ws_orphan = tmp.path().join("ws-orphan");
        let ws_active = tmp.path().join("ws-active");
        fs::create_dir_all(&ws_orphan).unwrap();
        fs::create_dir_all(&ws_active).unwrap();

        let size = 4096;
        let orphan = built_project(&targets, "orphan-1", 0, size);
        let active = built_project(&targets, "active-1", 0, size);
        let legacy = built_project(&targets, "legacy-1", 0, size);
        filetime::set_file_mtime(orphan.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        filetime::set_file_mtime(active.join(BUILD_SIZES_FILE), hours_ago(2)).unwrap();
        filetime::set_file_mtime(legacy.join(BUILD_SIZES_FILE), hours_ago(3)).unwrap();

        track_workspace(&orphan, &ws_orphan);
        track_workspace(&active, &ws_active);
        fs::remove_dir_all(&ws_orphan).unwrap();

        assert!(is_orphan_project(&orphan));
        assert!(!is_orphan_project(&active));
        assert!(!is_orphan_project(&legacy));

        let mut removed = Removed::default();
        let settings = GcSettings {
            projects_max_size: MaxSize::Bytes(1),
            ..GcSettings::default()
        };
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();

        assert!(!orphan.exists());
        assert!(active.exists());
        assert!(legacy.exists());
        assert_eq!(removed.projects, 1);
    }

    #[test]
    fn orphan_projects_are_evicted_before_older_active_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = tmp.path().join("targets");
        let ws_orphan = tmp.path().join("ws-orphan");
        let ws_old_active = tmp.path().join("ws-old-active");
        let ws_recent_active = tmp.path().join("ws-recent-active");
        fs::create_dir_all(&ws_orphan).unwrap();
        fs::create_dir_all(&ws_old_active).unwrap();
        fs::create_dir_all(&ws_recent_active).unwrap();

        let size = 64 * 1024;
        let recent_orphan = built_project(&targets, "orphan-1", 0, size);
        let old_active = built_project(&targets, "old-active-1", 0, size);
        let recent_active = built_project(&targets, "recent-active-1", 0, size);
        filetime::set_file_mtime(recent_orphan.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        filetime::set_file_mtime(old_active.join(BUILD_SIZES_FILE), hours_ago(9)).unwrap();
        filetime::set_file_mtime(recent_active.join(BUILD_SIZES_FILE), hours_ago(2)).unwrap();

        track_workspace(&recent_orphan, &ws_orphan);
        track_workspace(&old_active, &ws_old_active);
        track_workspace(&recent_active, &ws_recent_active);
        fs::remove_dir_all(&ws_orphan).unwrap();

        // Room for two of the three projects: the 1h-old orphan goes before the
        // 9h-old active project.
        let mut removed = Removed::default();
        let settings = GcSettings {
            projects_max_size: MaxSize::Bytes(5 * size as u64),
            ..GcSettings::default()
        };
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        assert!(!recent_orphan.exists());
        assert!(old_active.exists());
        assert!(recent_active.exists());
        assert_eq!(removed.projects, 1);

        // Under low disk space, orphans also go before older active projects.
        let orphan_disk = built_project(&targets, "orphan-disk-1", 0, 1);
        let active_disk = built_project(&targets, "active-disk-1", 0, 1);
        let projects = vec![
            IdleProject {
                dir: orphan_disk.clone(),
                idle: Duration::from_secs(3600),
                size: 100,
                orphan: true,
            },
            IdleProject {
                dir: active_disk.clone(),
                idle: Duration::from_secs(9 * 3600),
                size: 100,
                orphan: false,
            },
        ];
        let mut disk_removed = Removed::default();
        evict_projects(&targets, projects, 200, u64::MAX, 100, &mut disk_removed).unwrap();
        assert!(!orphan_disk.exists());
        assert!(active_disk.exists());
        assert_eq!(disk_removed.projects, 1);
    }

    #[test]
    fn shared_build_dir_stays_protected_while_any_workspace_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = tmp.path().join("targets");
        let ws_a = tmp.path().join("ws-a");
        let ws_b = tmp.path().join("ws-b");
        let ws_c = tmp.path().join("ws-c");
        fs::create_dir_all(&ws_a).unwrap();
        fs::create_dir_all(&ws_b).unwrap();
        fs::create_dir_all(&ws_c).unwrap();

        let shared = built_project(&targets, "shared-1", 0, 4096);
        filetime::set_file_mtime(shared.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();

        record_workspace_root(&shared, &ws_a).unwrap();
        record_workspace_root(&shared, &ws_b).unwrap();
        // Recording an already-present workspace is idempotent.
        record_workspace_root(&shared, &ws_b).unwrap();

        // Removing one checkout leaves the other alive: not an orphan.
        fs::remove_dir_all(&ws_a).unwrap();
        assert!(!is_orphan_project(&shared));

        let settings = GcSettings {
            projects_max_size: MaxSize::Bytes(1),
            ..GcSettings::default()
        };
        let mut removed = Removed::default();
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        assert!(shared.exists());
        assert_eq!(removed.projects, 0);

        // Recording a third checkout prunes the deleted one (which has no
        // checkout lock file left) and keeps live ones.
        track_workspace(&shared, &ws_c);
        let recorded = fs::read_to_string(shared.join(WORKSPACES_FILE)).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        let canon_b = crate::util::try_canonicalize(&ws_b).unwrap();
        let canon_c = crate::util::try_canonicalize(&ws_c).unwrap();
        assert_eq!(lines.len(), 2, "{recorded}");
        assert!(lines.contains(&canon_b.to_str().unwrap()));
        assert!(lines.contains(&canon_c.to_str().unwrap()));

        // Once every checkout is gone, it becomes an orphan and is evicted.
        fs::remove_dir_all(&ws_b).unwrap();
        fs::remove_dir_all(&ws_c).unwrap();
        assert!(is_orphan_project(&shared));

        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        assert!(!shared.exists());
        assert_eq!(removed.projects, 1);
    }

    #[test]
    fn orphan_eviction_respects_locks_and_conservative_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = tmp.path().join("targets");
        let ws_build_locked = tmp.path().join("ws-build-locked");
        let ws_checkout_locked = tmp.path().join("ws-checkout-locked");
        fs::create_dir_all(&ws_build_locked).unwrap();
        fs::create_dir_all(&ws_checkout_locked).unwrap();

        let build_locked = built_project(&targets, "build-locked-1", 0, 4096);
        filetime::set_file_mtime(build_locked.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        let build_lock_path = build_locked.join("debug/.cargo-build-lock");
        fs::write(&build_lock_path, "").unwrap();
        track_workspace(&build_locked, &ws_build_locked);
        fs::remove_dir_all(&ws_build_locked).unwrap();
        assert!(is_orphan_project(&build_locked));

        let checkout_locked = built_project(&targets, "checkout-locked-1", 0, 4096);
        filetime::set_file_mtime(checkout_locked.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        let canon_checkout_locked = crate::util::try_canonicalize(&ws_checkout_locked).unwrap();
        let checkout_lock_path = checkout_locked.join(checkout_lock_name(&canon_checkout_locked));
        fs::write(&checkout_lock_path, "").unwrap();
        record_workspace_root(&checkout_locked, &ws_checkout_locked).unwrap();
        fs::remove_dir_all(&ws_checkout_locked).unwrap();
        assert!(is_orphan_project(&checkout_locked));

        let build_lock = fs::File::open(&build_lock_path).unwrap();
        flock::lock_shared(&build_lock).unwrap();
        let checkout_lock = fs::File::open(&checkout_lock_path).unwrap();
        flock::lock_shared(&checkout_lock).unwrap();

        let mut removed = Removed::default();
        let settings = GcSettings {
            projects_max_size: MaxSize::Bytes(1),
            ..GcSettings::default()
        };
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        drop(build_lock);
        drop(checkout_lock);
        assert!(build_locked.exists());
        assert!(checkout_locked.exists());
        assert_eq!(removed.projects, 0);

        // Missing, empty, relative, mixed-invalid, and non-UTF-8 workspace files
        // must never be treated as orphans.
        let meta_dir = tmp.path().join("meta-check");
        fs::create_dir_all(&meta_dir).unwrap();
        assert!(!is_orphan_project(&meta_dir));

        fs::write(meta_dir.join(WORKSPACES_FILE), "").unwrap();
        assert!(!is_orphan_project(&meta_dir));

        fs::write(meta_dir.join(WORKSPACES_FILE), "\n  \n").unwrap();
        assert!(!is_orphan_project(&meta_dir));

        fs::write(meta_dir.join(WORKSPACES_FILE), "relative/workspace\n").unwrap();
        assert!(!is_orphan_project(&meta_dir));

        let missing_abs = tmp.path().join("definitely-missing");
        fs::write(
            meta_dir.join(WORKSPACES_FILE),
            format!("{}\nrelative/workspace\n", missing_abs.display()),
        )
        .unwrap();
        assert!(!is_orphan_project(&meta_dir));

        fs::write(meta_dir.join(WORKSPACES_FILE), [0xffu8, 0xfe]).unwrap();
        assert!(!is_orphan_project(&meta_dir));

        // Permission error checking existence must be treated conservatively.
        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let perm_dir = tmp.path().join("perm-check");
            fs::create_dir_all(&perm_dir).unwrap();
            let restricted = tmp.path().join("restricted-parent");
            let hidden_ws = restricted.join("ws");
            fs::create_dir_all(&hidden_ws).unwrap();
            record_workspace_root(&perm_dir, &hidden_ws).unwrap();
            fs::set_permissions(&restricted, fs::Permissions::from_mode(0o000)).unwrap();
            let orphan = is_orphan_project(&perm_dir);
            fs::set_permissions(&restricted, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(!orphan);
        }
    }

    #[test]
    fn untracked_checkout_lock_blocks_orphan_eviction() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = tmp.path().join("targets");
        let ws_old = tmp.path().join("ws-old");
        let ws_new = tmp.path().join("ws-new");
        fs::create_dir_all(&ws_old).unwrap();
        fs::create_dir_all(&ws_new).unwrap();

        // Simulate an upgrade: an older Cargo created a checkout lock for
        // ws_old without writing .cargo-gc-workspaces, then a newer Cargo
        // built ws_new into the same shared build-dir.
        let shared = built_project(&targets, "shared-upgrade-1", 0, 4096);
        filetime::set_file_mtime(shared.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        let canon_old = crate::util::try_canonicalize(&ws_old).unwrap();
        let canon_new = crate::util::try_canonicalize(&ws_new).unwrap();
        fs::write(shared.join(checkout_lock_name(&canon_old)), "").unwrap();
        fs::write(shared.join(checkout_lock_name(&canon_new)), "").unwrap();
        record_workspace_root(&shared, &ws_new).unwrap();

        // Deleting ws_new must not classify the build-dir as an orphan while
        // ws_old's checkout lock is unaccounted for.
        fs::remove_dir_all(&ws_new).unwrap();
        assert!(!is_orphan_project(&shared));

        let settings = GcSettings {
            projects_max_size: MaxSize::Bytes(1),
            ..GcSettings::default()
        };
        let mut removed = Removed::default();
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        assert!(shared.exists());
        assert_eq!(removed.projects, 0);

        // Contrast: when both checkouts were tracked by this Cargo, pruning
        // keeps a deleted checkout's entry while its lock file still exists, so
        // once both checkouts are deleted all lock files are accounted for.
        let ws_a = tmp.path().join("ws-a");
        let ws_b = tmp.path().join("ws-b");
        fs::create_dir_all(&ws_a).unwrap();
        fs::create_dir_all(&ws_b).unwrap();
        let tracked = built_project(&targets, "tracked-shared-1", 0, 4096);
        filetime::set_file_mtime(tracked.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        let canon_a = crate::util::try_canonicalize(&ws_a).unwrap();
        let canon_b = crate::util::try_canonicalize(&ws_b).unwrap();
        fs::write(tracked.join(checkout_lock_name(&canon_a)), "").unwrap();
        record_workspace_root(&tracked, &ws_a).unwrap();
        fs::remove_dir_all(&ws_a).unwrap();

        fs::write(tracked.join(checkout_lock_name(&canon_b)), "").unwrap();
        record_workspace_root(&tracked, &ws_b).unwrap();
        assert!(!is_orphan_project(&tracked));

        fs::remove_dir_all(&ws_b).unwrap();
        assert!(is_orphan_project(&tracked));
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        assert!(!tracked.exists());
        assert_eq!(removed.projects, 1);
    }

    #[test]
    fn special_workspace_paths_and_read_errors_preserve_protection() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = tmp.path().join("targets");
        let settings = GcSettings {
            projects_max_size: MaxSize::Bytes(1),
            ..GcSettings::default()
        };

        // Untracked marker (e.g. non-representable path) must never be wiped
        // out by a subsequent normal checkout build.
        let marked = built_project(&targets, "marked-1", 0, 4096);
        filetime::set_file_mtime(marked.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        let ws_normal = tmp.path().join("ws-normal");
        fs::create_dir_all(&ws_normal).unwrap();
        record_workspace_root(&marked, Path::new("relative-untrackable")).unwrap();
        record_workspace_root(&marked, &ws_normal).unwrap();
        fs::remove_dir_all(&ws_normal).unwrap();
        assert!(!is_orphan_project(&marked));
        let mut removed = Removed::default();
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        assert!(marked.exists());
        assert_eq!(removed.projects, 0);

        // Non-NotFound read error (invalid UTF-8) must fail without
        // overwriting the existing file.
        let corrupt = built_project(&targets, "corrupt-1", 0, 4096);
        filetime::set_file_mtime(corrupt.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        let ws_live = tmp.path().join("ws-live");
        fs::create_dir_all(&ws_live).unwrap();
        let raw_bytes = [0xffu8, 0xfe, 0x00];
        fs::write(corrupt.join(WORKSPACES_FILE), raw_bytes).unwrap();
        assert!(record_workspace_root(&corrupt, &ws_live).is_err());
        assert_eq!(fs::read(corrupt.join(WORKSPACES_FILE)).unwrap(), raw_bytes);
        assert!(!is_orphan_project(&corrupt));

        // Unix paths with newlines or non-UTF-8 bytes are encoded losslessly
        // and preserved when a normal checkout builds into the same build-dir.
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;

            let special = built_project(&targets, "special-unix-1", 0, 4096);
            filetime::set_file_mtime(special.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
            let ws_newline = tmp.path().join("ws-with-\n-newline");
            let ws_non_utf8 = tmp.path().join(OsStr::from_bytes(b"ws-bad-\xff-utf8"));
            let ws_plain = tmp.path().join("ws-plain");
            fs::create_dir_all(&ws_newline).unwrap();
            fs::create_dir_all(&ws_plain).unwrap();
            let created_non_utf8 = fs::create_dir_all(&ws_non_utf8).is_ok();

            // Always verify lossless round-tripping of non-UTF-8 Unix paths
            // even on filesystems (such as APFS) that reject invalid UTF-8 names.
            let encoded_non_utf8 = encode_workspace_entry(&ws_non_utf8);
            assert!(encoded_non_utf8.starts_with(UNIX_HEX_PREFIX));
            assert_eq!(
                decode_workspace_entry(&encoded_non_utf8).as_deref(),
                Some(ws_non_utf8.as_path())
            );

            track_workspace(&special, &ws_newline);
            if created_non_utf8 {
                track_workspace(&special, &ws_non_utf8);
            }
            track_workspace(&special, &ws_plain);

            // Deleting the plain checkout must keep protection while special
            // checkouts still exist.
            fs::remove_dir_all(&ws_plain).unwrap();
            assert!(!is_orphan_project(&special));
            collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
            assert!(special.exists());

            // Deleting the special checkouts makes it a confirmed orphan.
            fs::remove_dir_all(&ws_newline).unwrap();
            if created_non_utf8 {
                fs::remove_dir_all(&ws_non_utf8).unwrap();
            }
            assert!(is_orphan_project(&special));
            collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
            assert!(!special.exists());
            assert_eq!(removed.projects, 1);
        }
    }

    #[test]
    fn remove_project_rechecks_eligibility_after_locking() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = tmp.path().join("targets");

        // Case 1: scanned as a recent orphan, then a new checkout registers a
        // live workspace before eviction locks the project.
        let ws_gone = tmp.path().join("ws-gone");
        let ws_rebuilt = tmp.path().join("ws-rebuilt");
        fs::create_dir_all(&ws_gone).unwrap();
        fs::create_dir_all(&ws_rebuilt).unwrap();

        let revived = built_project(&targets, "revived-1", 0, 4096);
        filetime::set_file_mtime(revived.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        track_workspace(&revived, &ws_gone);
        fs::remove_dir_all(&ws_gone).unwrap();
        assert!(is_orphan_project(&revived));

        let stale_scan = vec![IdleProject {
            dir: revived.clone(),
            idle: Duration::from_secs(3600),
            size: 100,
            orphan: true,
        }];

        // Simulate another checkout completing a build before remove_project runs.
        record_workspace_root(&revived, &ws_rebuilt).unwrap();
        let mut removed = Removed::default();
        evict_projects(&targets, stale_scan, 100, 1, 0, &mut removed).unwrap();
        assert!(revived.exists());
        assert_eq!(removed.projects, 0);

        // Case 2: scanned as older than 6 hours, then rebuilt right before
        // eviction acquires locks.
        let refreshed = built_project(&targets, "refreshed-1", 0, 4096);
        filetime::set_file_mtime(refreshed.join(BUILD_SIZES_FILE), hours_ago(9)).unwrap();
        let stale_age_scan = vec![IdleProject {
            dir: refreshed.clone(),
            idle: Duration::from_secs(9 * 3600),
            size: 100,
            orphan: false,
        }];
        touch(&refreshed.join(BUILD_SIZES_FILE), FileTime::now()).unwrap();
        evict_projects(&targets, stale_age_scan, 100, 1, 0, &mut removed).unwrap();
        assert!(refreshed.exists());
        assert_eq!(removed.projects, 0);

        // Case 3: an active workspace-file lock prevents removal.
        let ws_lock_held = tmp.path().join("ws-lock-held");
        fs::create_dir_all(&ws_lock_held).unwrap();
        let locked = built_project(&targets, "ws-lock-1", 0, 4096);
        filetime::set_file_mtime(locked.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        track_workspace(&locked, &ws_lock_held);
        fs::remove_dir_all(&ws_lock_held).unwrap();
        let _ws_lock = lock_workspaces_file(&locked).unwrap();
        let locked_scan = vec![IdleProject {
            dir: locked.clone(),
            idle: Duration::from_secs(3600),
            size: 100,
            orphan: true,
        }];
        evict_projects(&targets, locked_scan, 100, 1, 0, &mut removed).unwrap();
        assert!(locked.exists());
        assert_eq!(removed.projects, 0);
    }

    #[test]
    fn external_project_lock_blocks_removal_while_build_enters() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = tmp.path().join("targets");
        let ws = tmp.path().join("ws-orphan");
        fs::create_dir_all(&ws).unwrap();

        let orphan = built_project(&targets, "proj-lock-1", 0, 4096);
        filetime::set_file_mtime(orphan.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        track_workspace(&orphan, &ws);
        fs::remove_dir_all(&ws).unwrap();
        assert!(is_orphan_project(&orphan));

        // Simulate a new build entering `orphan` (e.g. a new checkout or new
        // profile like `release`) by holding the external shared lifecycle lock
        // while no lock files inside `orphan` are held yet.
        let lock_path = project_lock_path(&targets, &orphan).unwrap();
        let shared_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        flock::lock_shared(&shared_lock).unwrap();

        let settings = GcSettings {
            projects_max_size: MaxSize::Bytes(1),
            ..GcSettings::default()
        };
        let mut removed = Removed::default();
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        assert!(orphan.exists());
        assert_eq!(removed.projects, 0);

        // Once the concurrent build releases the shared project lifecycle lock,
        // GC evicts the orphan and cleans up the external lock file.
        drop(shared_lock);
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        assert!(!orphan.exists());
        #[cfg(unix)]
        assert!(!lock_path.exists());
        assert_eq!(removed.projects, 1);
    }

    #[test]
    fn missing_checkout_lock_preserves_six_hour_protection() {
        let tmp = tempfile::tempdir().unwrap();
        let targets = tmp.path().join("targets");
        let ws = tmp.path().join("ws-no-fgl");
        fs::create_dir_all(&ws).unwrap();

        // Without any `.cargo-checkout-lock-*` (e.g. fine-grain locking
        // disabled), GC cannot prove all checkouts were recorded and must keep
        // the 6-hour protection window.
        let dir = built_project(&targets, "no-fgl-1", 0, 4096);
        filetime::set_file_mtime(dir.join(BUILD_SIZES_FILE), hours_ago(1)).unwrap();
        record_workspace_root(&dir, &ws).unwrap();
        fs::remove_dir_all(&ws).unwrap();
        assert!(!is_orphan_project(&dir));

        let settings = GcSettings {
            projects_max_size: MaxSize::Bytes(1),
            ..GcSettings::default()
        };
        let mut removed = Removed::default();
        collect_idle_projects(&targets, &[], &settings, &mut removed).unwrap();
        assert!(dir.exists());
        assert_eq!(removed.projects, 0);
    }

    #[test]
    fn links_to_libraries_do_not_count_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let unit = tmp.path().join("debug/build/bar/1/out");
        let links = tmp.path().join("debug").join(OUT_LINKS_DIR).join("t.deps");
        fs::create_dir_all(&unit).unwrap();
        fs::create_dir_all(&links).unwrap();
        fs::write(unit.join("libbar.rlib"), "12345").unwrap();
        fs::hard_link(unit.join("libbar.rlib"), links.join("libbar.rlib")).unwrap();
        assert_eq!(build_dir_size(tmp.path()), 5);
    }

    #[test]
    fn project_sizes_are_cached_until_the_next_build() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-du-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let dir = built_project(&tmp, "foo-1", 2, 4096);
        let measured = project_size(&dir);
        // Not walked again: a stale cache shows.
        fs::write(dir.join(SIZE_CACHE_FILE), "7").unwrap();
        let cached = project_size(&dir);
        // A build since makes it measure again.
        filetime::set_file_mtime(dir.join(SIZE_CACHE_FILE), days_ago(3)).unwrap();
        let rebuilt = project_size(&dir);
        let _ = fs::remove_dir_all(&tmp);
        assert!(measured >= 2 * 4096, "{measured}");
        assert_eq!(cached, 7);
        // Measured again (now with the cache file in it).
        assert!(rebuilt >= measured && rebuilt < measured + 64, "{rebuilt}");
    }

    #[test]
    fn free_space_kept() {
        let gib = 1024 * 1024 * 1024;
        assert_eq!(min_free_space(100 * gib), 5 * gib);
        assert_eq!(min_free_space(1000 * gib), 20 * gib);
    }

    #[test]
    fn foreign_outputs() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-foreign-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("debug");
        let cross = tmp.join("wasm32-unknown-unknown/debug");
        for p in [&profile, &cross] {
            fs::create_dir_all(p.join("deps")).unwrap();
            fs::write(p.join(".cargo-lock"), "").unwrap();
            fs::write(p.join("deps/libfoo.rlib"), "x").unwrap();
            fs::write(p.join("foo"), "bin").unwrap();
        }
        fs::create_dir_all(profile.join("incremental/foo-1/s-1")).unwrap();
        for f in [
            "deps/libfoo.rlib",
            "deps",
            "incremental/foo-1/s-1",
            "incremental/foo-1",
            "incremental",
        ] {
            filetime::set_file_mtime(profile.join(f), days_ago(1)).unwrap();
        }
        // Written a moment ago: a build may be running.
        let mut removed = Removed::default();
        collect_foreign_outputs(&tmp, Duration::from_secs(3600), &mut removed).unwrap();
        let result = (
            profile.join("deps").exists(),
            profile.join("incremental").exists(),
            profile.join("foo").exists(),
            cross.join("deps").exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, false, true, true, 2));
    }

    fn days_ago(days: i64) -> FileTime {
        FileTime::from_unix_time(FileTime::now().unix_seconds() - days * 24 * 3600, 0)
    }

    #[test]
    fn superseded_variants() {
        let tmp =
            std::env::temp_dir().join(format!("build-dir-gc-variants-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let unit = |name: &str, variant: Option<&str>| {
            let dir = tmp.join(name);
            fs::create_dir_all(&dir).unwrap();
            if let Some(v) = variant {
                fs::write(dir.join(VARIANT_FILE), v).unwrap();
            }
            dir
        };
        // a: replaced by a newer build two days ago -> removed.
        // b: the newest of variant 1 -> kept.
        // c: replaced, but used within a day -> kept.
        // d: the only unit of variant 2 -> kept.
        // e: no variant recorded (built before) -> kept.
        // f: replaced by g, which this build uses -> removed.
        let units = vec![
            (unit("a", Some("1")), days_ago(3)),
            (unit("b", Some("1")), days_ago(2)),
            (unit("c", Some("3")), FileTime::now()),
            (unit("c2", Some("3")), FileTime::now()),
            (unit("d", Some("2")), days_ago(5)),
            (unit("e", None), days_ago(5)),
            (unit("f", Some("4")), days_ago(2)),
            (unit("g", Some("4")), days_ago(9)),
        ];
        let mut live = HashSet::default();
        live.insert(tmp.join("g"));
        let mut units = units;
        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        remove_superseded_variants(&mut units, None, &live, day, &mut removed).unwrap();
        let mut left: Vec<_> = units
            .iter()
            .map(|(u, _)| u.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        left.sort();
        let gone = (tmp.join("a").exists(), tmp.join("f").exists());
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(left, ["b", "c", "c2", "d", "e", "g"]);
        assert_eq!(gone, (false, false));
        assert_eq!(removed.count, 2);
    }

    #[cfg(unix)]
    #[test]
    fn orphan_outputs() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-orphans-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let profile = tmp.join("target/debug");
        let unit = tmp.join("build-dir/unit");
        fs::create_dir_all(profile.join("examples")).unwrap();
        fs::create_dir_all(&unit).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();
        let output = |rel: &str, linked: bool, time: FileTime| {
            let path = profile.join(rel);
            fs::write(&path, "bin").unwrap();
            fs::write(path.with_extension("d"), "").unwrap();
            if linked {
                fs::hard_link(&path, unit.join(rel.replace('/', "-"))).unwrap();
            }
            filetime::set_file_mtime(&path, time).unwrap();
            path
        };
        let orphan = output("examples/old", false, days_ago(3));
        let linked = output("app", true, days_ago(3));
        let recent = output("fresh", false, FileTime::now());
        let not_cargo = profile.join("notes.txt");
        fs::write(&not_cargo, "mine").unwrap();
        filetime::set_file_mtime(&not_cargo, days_ago(3)).unwrap();

        let mut removed = Removed::default();
        let day = Duration::from_secs(24 * 3600);
        collect_orphan_outputs(&tmp.join("target"), day, &mut removed).unwrap();
        let result = (
            orphan.exists(),
            orphan.with_extension("d").exists(),
            linked.exists(),
            recent.exists(),
            not_cargo.exists(),
            removed.count,
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, false, true, true, true, 1));
    }

    #[test]
    fn tmp_entries_age_out() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-tmp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("debug/build")).unwrap();
        for (name, time) in [("old", days_ago(3)), ("touched", days_ago(3))] {
            let dir = tmp.join("tmp").join(name).join("deep");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("file"), "").unwrap();
            for p in [
                dir.join("file"),
                dir.clone(),
                dir.parent().unwrap().to_path_buf(),
            ] {
                filetime::set_file_mtime(&p, time).unwrap();
            }
        }
        // A test wrote deep inside it today, next to a stale test dir.
        let stale = tmp.join("tmp/touched/stale");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("file"), "").unwrap();
        filetime::set_file_mtime(stale.join("file"), days_ago(3)).unwrap();
        filetime::set_file_mtime(&stale, days_ago(3)).unwrap();
        filetime::set_file_mtime(tmp.join("tmp/touched/deep/file"), FileTime::now()).unwrap();

        let mut removed = Removed::default();
        let settings = GcSettings {
            max_size: MaxSize::None,
            ..GcSettings::default()
        };
        collect(
            &tmp,
            &HashSet::default(),
            0,
            FileTime::now(),
            &settings,
            None,
            &mut removed,
        )
        .unwrap();
        let result = (
            tmp.join("tmp/old").exists(),
            tmp.join("tmp/touched/deep/file").exists(),
            stale.exists(),
        );
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(result, (false, true, false));
    }

    #[test]
    fn largest_recent_build() {
        let tmp = std::env::temp_dir().join(format!("build-dir-gc-sizes-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        // An entry older than the window no longer counts.
        fs::write(tmp.join(BUILD_SIZES_FILE), "1 999999\n").unwrap();
        assert_eq!(record_build_size(&tmp, 800, day).unwrap(), 800);
        assert_eq!(record_build_size(&tmp, 100, day).unwrap(), 800);
        assert_eq!(record_build_size(&tmp, 900, day).unwrap(), 900);
        let lines = fs::read_to_string(tmp.join(BUILD_SIZES_FILE)).unwrap();
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(lines.lines().count(), 3);
    }
}
