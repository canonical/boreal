use std::{
    collections::HashSet,
    env, fs, io,
    path::{Component, Path, PathBuf},
    process::Command,
};

use enum_map::{Enum, EnumMap};
use git2::{Error, ErrorClass, ErrorCode};

mod spec {
    pub struct Remote {
        pub name: &'static str,
        pub url: &'static str,
    }

    pub struct Worktree {
        pub name: &'static str,
        /// A relative path under `<cache>/<repo>-<uid>.worktrees`. Nested checkout
        /// paths must not be tracked by the enclosing checkout.
        pub path: &'static str,
        /// A local branch name. If absent, Git creates an unborn checkout and
        /// `name` must match the last component of `path`.
        pub branch: &'static str,
    }

    pub struct Repository {
        /// :r! python3 -c 'import uuid; print(uuid.uuid4())'
        pub uid: &'static str,
        pub name: &'static str,
        pub remotes: &'static [Remote],
        pub worktrees: &'static [Worktree],
    }
}

pub trait Repository: Enum {
    fn spec(&self) -> &'static spec::Repository;
}

impl TryFrom<spec::Repository> for git2::Repository {
    type Error = Error;

    fn try_from(spec: spec::Repository) -> Result<Self, Self::Error> {
        reconcile(Path::new(CACHE_ROOT), &spec)
    }
}

fn reconcile(root: &Path, spec: &spec::Repository) -> Result<git2::Repository, Error> {
    validate_spec(spec)?;
    fs::create_dir_all(root).map_err(wrap_error)?;
    let root = root.canonicalize().map_err(wrap_error)?;
    let id = format!("{}-{}", spec.name, spec.uid);
    let repo_path = root.join(&id);
    let worktree_root = checkout_root(&repo_path, ".worktrees");
    let dynamic_root = checkout_root(&repo_path, ".dynamic-worktrees");
    let repo = if is_directory(&repo_path)? {
        git2::Repository::open_bare(&repo_path)?
    } else {
        git2::Repository::init_opts(
            &repo_path,
            git2::RepositoryInitOptions::new()
                .bare(true)
                .external_template(false),
        )?
    };

    // Keep configured remotes available for a separate fetch/branch setup step.
    for remote in spec.remotes {
        match repo.find_remote(remote.name) {
            Ok(existing) if existing.url_bytes() != remote.url.as_bytes() => {
                repo.remote_set_url(remote.name, remote.url)?;
            }
            Ok(_) => {}
            Err(error) if error.code() == ErrorCode::NotFound => {
                repo.remote(remote.name, remote.url)?;
            }
            Err(error) => return Err(error),
        }
    }

    reconcile_worktrees(&repo, &worktree_root, &dynamic_root, spec.worktrees)?;
    for name in repo.remotes()?.iter() {
        let name = entry_name(name?)?;
        if !spec.remotes.iter().any(|remote| remote.name == name) {
            repo.remote_delete(name)?;
        }
    }

    Ok(repo)
}

fn validate_spec(spec: &spec::Repository) -> Result<(), Error> {
    if !is_component(spec.name) || !is_component(spec.uid) {
        return Err(Error::new(
            ErrorCode::InvalidSpec,
            ErrorClass::Config,
            "repository name and UID must be path components",
        ));
    }

    let mut names = HashSet::new();
    for remote in spec.remotes {
        if remote.name.contains('\0')
            || !git2::Remote::is_valid_name(remote.name)
            || remote.url.is_empty()
            || remote.url.contains('\0')
            || !names.insert(remote.name)
        {
            return Err(Error::new(
                ErrorCode::InvalidSpec,
                ErrorClass::Config,
                "invalid or duplicate remote spec",
            ));
        }
    }

    names.clear();
    let mut paths = HashSet::new();
    let mut branches = HashSet::new();
    for tree in spec.worktrees {
        let branch = tree.branch;
        if !is_component(tree.name)
            || !tree
                .path
                .split('/')
                .all(|part| is_component(part) && part != ".git")
            || branch.starts_with('-')
            || branch.contains('\0')
            || !git2::Reference::is_valid_name(&format!("refs/heads/{branch}"))
            || !names.insert(tree.name)
            || !paths.insert(tree.path)
            || !branches.insert(branch)
        {
            return Err(Error::new(
                ErrorCode::InvalidSpec,
                ErrorClass::Config,
                "invalid or duplicate worktree spec",
            ));
        }
    }
    Ok(())
}

fn reconcile_worktrees(
    repo: &git2::Repository,
    root: &Path,
    dynamic_root: &Path,
    specs: &[spec::Worktree],
) -> Result<(), Error> {
    is_directory(root)?;
    is_directory(dynamic_root)?;
    let registrations = repo.path().join("worktrees");
    is_directory(&registrations)?;
    let mut ready = HashSet::new();
    let mut stale = Vec::new();

    for name in repo.worktrees()?.iter() {
        let name = entry_name(name?)?;
        let tree = repo.find_worktree(name)?;
        let path = tree.path();
        if !is_component(name) {
            return Err(Error::new(
                ErrorCode::Invalid,
                ErrorClass::Worktree,
                "invalid worktree registration name",
            ));
        }
        let desired = specs.iter().find(|spec| spec.name == name);
        let dynamic = path.starts_with(dynamic_root);
        let exists = if dynamic {
            if path != dynamic_root.join(name) {
                return Err(Error::new(
                    ErrorCode::Invalid,
                    ErrorClass::Worktree,
                    "dynamic worktree path does not match its registration name",
                ));
            }
            managed_directory(dynamic_root, path)?
        } else {
            managed_directory(root, path)?
        };
        if desired.is_some_and(|spec| path != root.join(spec.path)) {
            return Err(Error::new(
                ErrorCode::Modified,
                ErrorClass::Worktree,
                "configured worktree path has drifted",
            ));
        }

        let registration = registrations.join(name);
        if !is_directory(&registration)? {
            return Err(Error::new(
                ErrorCode::NotFound,
                ErrorClass::Worktree,
                "missing worktree registration directory",
            ));
        }
        let commondir = fs::read_to_string(registration.join("commondir")).map_err(wrap_error)?;
        if registration
            .join(commondir.trim_end_matches('\n'))
            .canonicalize()
            .map_err(wrap_error)?
            != repo.path()
        {
            return Err(Error::new(
                ErrorCode::Invalid,
                ErrorClass::Worktree,
                "worktree registration belongs to another repository",
            ));
        }

        let checkout = if exists {
            tree.validate()?;
            let checkout = git2::Repository::open(path)?;
            if !checkout.is_worktree() || checkout.path() != registration {
                return Err(Error::new(
                    ErrorCode::Invalid,
                    ErrorClass::Worktree,
                    "worktree path does not match its registration",
                ));
            }
            if let Some(spec) = desired {
                let expected = format!("refs/heads/{}", spec.branch);
                if checkout.find_reference("HEAD")?.symbolic_target()? != Some(expected.as_str()) {
                    return Err(Error::new(
                        ErrorCode::Modified,
                        ErrorClass::Worktree,
                        "configured worktree branch has drifted",
                    ));
                }
                ready.insert(spec.name);
                continue;
            }
            Some(checkout)
        } else {
            None
        };
        if dynamic {
            continue;
        }
        if tree.is_locked()? != git2::WorktreeLockStatus::Unlocked {
            return Err(Error::new(
                ErrorCode::Locked,
                ErrorClass::Worktree,
                "refusing to remove a locked worktree",
            ));
        }
        if specs
            .iter()
            .map(|spec| root.join(spec.path))
            .any(|desired| desired != path && desired.starts_with(path))
        {
            return Err(Error::new(
                ErrorCode::Conflict,
                ErrorClass::Worktree,
                "refusing to prune a worktree containing a configured checkout",
            ));
        }
        stale.push((tree, checkout));
    }

    for (tree, _) in &stale {
        if stale.iter().any(|(child, checkout)| {
            checkout.is_some()
                && child.path() != tree.path()
                && child.path().starts_with(tree.path())
        }) {
            return Err(Error::new(
                ErrorCode::Conflict,
                ErrorClass::Worktree,
                "refusing to prune a worktree while a nested checkout still exists",
            ));
        }
    }

    let mut pending = Vec::new();
    for spec in specs.iter().filter(|spec| !ready.contains(spec.name)) {
        let path = root.join(spec.path);
        if managed_directory(root, &path)? && !stale.iter().any(|(tree, _)| tree.path() == path) {
            return Err(Error::new(
                ErrorCode::Exists,
                ErrorClass::Worktree,
                "worktree target already exists",
            ));
        }
        let branch = match repo.find_branch(spec.branch, git2::BranchType::Local) {
            Ok(branch) => {
                branch.get().peel_to_commit()?;
                Some(branch.into_reference())
            }
            Err(error) if error.code() == ErrorCode::NotFound => {
                if path.file_name().is_none_or(|name| name != spec.name) {
                    return Err(Error::new(
                        ErrorCode::InvalidSpec,
                        ErrorClass::Config,
                        "an unborn worktree's name must match its directory name",
                    ));
                }
                None
            }
            Err(error) => return Err(error),
        };
        pending.push((spec, path, branch));
    }

    for (tree, checkout) in stale {
        prune_worktree(&tree, checkout.as_ref())?;
    }
    pending.sort_by_key(|(_, path, _)| path.components().count());
    for (spec, path, branch) in pending {
        if managed_directory(root, &path)? {
            return Err(Error::new(
                ErrorCode::Exists,
                ErrorClass::Worktree,
                "worktree target already exists",
            ));
        }
        fs::create_dir_all(path.parent().unwrap()).map_err(wrap_error)?;
        match branch {
            Some(branch) => {
                let mut options = git2::WorktreeAddOptions::new();
                options.reference(Some(&branch));
                repo.worktree(spec.name, &path, Some(&options))?;
            }
            None => {
                if is_directory(&registrations.join(spec.name))? {
                    return Err(Error::new(
                        ErrorCode::Exists,
                        ErrorClass::Worktree,
                        "orphan worktree registration already exists",
                    ));
                }
                add_orphan_worktree(repo, &path, spec.branch)?;
            }
        }
    }
    Ok(())
}

fn checkout_root(repo_path: &Path, suffix: &str) -> PathBuf {
    let mut name = repo_path.file_name().unwrap().to_os_string();
    name.push(suffix);
    repo_path.with_file_name(name)
}

fn prune_worktree(tree: &git2::Worktree, checkout: Option<&git2::Repository>) -> Result<(), Error> {
    if let Some(checkout) = checkout {
        // libgit2's working-tree pruning deletes recursively without checking status.
        let mut status = git2::StatusOptions::new();
        status.include_untracked(true).include_ignored(true);
        if checkout
            .find_reference("HEAD")?
            .symbolic_target()?
            .is_none()
            || checkout.state() != git2::RepositoryState::Clean
            || !checkout.submodules()?.is_empty()
            || !checkout.statuses(Some(&mut status))?.is_empty()
        {
            return Err(Error::new(
                ErrorCode::Conflict,
                ErrorClass::Worktree,
                "refusing to remove a dirty or detached worktree or one with submodules",
            ));
        }
    }
    let mut options = git2::WorktreePruneOptions::new();
    options
        .valid(checkout.is_some())
        .working_tree(checkout.is_some());
    if !tree.is_prunable(Some(&mut options))? {
        return Err(Error::new(
            ErrorCode::Invalid,
            ErrorClass::Worktree,
            "worktree is not prunable",
        ));
    }
    tree.prune(Some(&mut options))
}

fn add_orphan_worktree(repo: &git2::Repository, path: &Path, branch: &str) -> Result<(), Error> {
    // libgit2's worktree API requires a branch that already points to a commit.
    let output = Command::new("git")
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .current_dir(repo.path())
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "worktree.useRelativePaths=false",
            "worktree",
            "add",
            "--orphan",
            "-b",
            branch,
            "--",
        ])
        .arg(path)
        .output()
        .map_err(wrap_error)?;
    if !output.status.success() {
        return Err(Error::new(
            ErrorCode::GenericError,
            ErrorClass::Worktree,
            format!(
                "git worktree add --orphan failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(())
}

fn managed_directory(root: &Path, path: &Path) -> Result<bool, Error> {
    let outside = || {
        Error::new(
            ErrorCode::Invalid,
            ErrorClass::Worktree,
            "worktree is outside the managed directory",
        )
    };
    let relative = path.strip_prefix(root).map_err(|_| outside())?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(name) if name != ".git"))
    {
        return Err(outside());
    }

    let mut directory = root.to_owned();
    for part in relative {
        directory.push(part);
        if !is_directory(&directory)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn is_component(value: &str) -> bool {
    !value.contains('\0')
        && Path::new(value)
            .file_name()
            .is_some_and(|name| name == value)
}

fn is_directory(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(Error::new(
            ErrorCode::Exists,
            ErrorClass::Os,
            "expected a real directory, not a symlink or file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::new(
            ErrorCode::GenericError,
            ErrorClass::Os,
            &format!("failed to stat directory: {error}"),
        )),
    }
}

fn entry_name(name: Option<&str>) -> Result<&str, Error> {
    name.ok_or_else(|| {
        Error::new(
            ErrorCode::Invalid,
            ErrorClass::Repository,
            "missing Git entry name",
        )
    })
}

fn wrap_error(error: io::Error) -> Error {
    let message = error.to_string();
    let code = match error.kind() {
        io::ErrorKind::NotFound => ErrorCode::NotFound,
        io::ErrorKind::AlreadyExists => ErrorCode::Exists,
        _ => ErrorCode::GenericError,
    };
    Error::new(code, ErrorClass::Os, &message)
}

pub const CACHE_ROOT: &str = "/var/cache/cachy/git";
pub struct CacheManager<R: Repository> {
    repos: EnumMap<R, git2::Repository>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::DirBuilderExt,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("cachy-reconcile-{}-{id}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create test directory: {error}"),
                }
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const BASE: spec::Repository = spec::Repository {
        name: "example",
        uid: "fixture",
        remotes: &[spec::Remote {
            name: "origin",
            url: "file:///old",
        }],
        worktrees: &[],
    };
    const CHECKOUT: spec::Worktree = spec::Worktree {
        name: "build",
        path: "checkout",
        branch: "build",
    };

    fn seed(root: &Path, branch: &str) {
        let repo = reconcile(root, &BASE).unwrap();
        let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        let tree = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        repo.commit(
            Some(&format!("refs/heads/{branch}")),
            &signature,
            &signature,
            "fixture",
            &tree,
            &[],
        )
        .unwrap();
    }

    #[test]
    fn test_reconcile_updates_remotes_and_adds_then_prunes_worktree() {
        let root = Scratch::new();
        seed(&root.0, "build");
        let desired = spec::Repository {
            remotes: &[
                spec::Remote {
                    name: "origin",
                    url: "file:///updated",
                },
                spec::Remote {
                    name: "backup",
                    url: "file:///backup",
                },
            ],
            worktrees: &[CHECKOUT],
            ..BASE
        };

        reconcile(&root.0, &desired).unwrap();
        let repo = reconcile(&root.0, &desired).unwrap();
        assert_eq!(
            repo.find_remote("origin").unwrap().url().unwrap(),
            "file:///updated"
        );
        assert!(repo.find_remote("backup").is_ok());
        let path = repo.find_worktree("build").unwrap().path().to_owned();
        let checkout = git2::Repository::open(&path).unwrap();
        assert_eq!(checkout.head().unwrap().name().unwrap(), "refs/heads/build");

        let repo = reconcile(
            &root.0,
            &spec::Repository {
                remotes: &[],
                ..BASE
            },
        )
        .unwrap();
        assert!(repo.remotes().unwrap().is_empty());
        assert!(repo.worktrees().unwrap().is_empty());
        assert!(!path.exists());
        assert!(repo.find_branch("build", git2::BranchType::Local).is_ok());
    }

    #[test]
    fn test_reconcile_preserves_dirty_worktree_and_recreates_missing_checkout() {
        let root = Scratch::new();
        seed(&root.0, "build");
        let desired = spec::Repository {
            worktrees: &[CHECKOUT],
            ..BASE
        };
        let repo = reconcile(&root.0, &desired).unwrap();
        let path = repo.find_worktree("build").unwrap().path().to_owned();
        fs::write(path.join("untracked"), "keep this").unwrap();

        let error = reconcile(&root.0, &BASE).err().unwrap();
        assert_eq!(
            (error.code(), error.class()),
            (ErrorCode::Conflict, ErrorClass::Worktree)
        );
        assert!(error.message().contains("dirty"));
        assert!(path.join("untracked").is_file());

        fs::remove_dir_all(&path).unwrap();
        reconcile(&root.0, &desired).unwrap();
        assert!(path.join(".git").is_file());
    }

    #[test]
    fn test_reconcile_keeps_dynamic_worktrees_when_pruning_static_worktrees() {
        let root = Scratch::new();
        seed(&root.0, "build");
        let desired = spec::Repository {
            worktrees: &[CHECKOUT],
            ..BASE
        };
        let repo = reconcile(&root.0, &desired).unwrap();
        let commit = repo
            .find_reference("refs/heads/build")
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let branch = repo
            .branch("draft", &commit, false)
            .unwrap()
            .into_reference();
        let dynamic_root = checkout_root(repo.path(), ".dynamic-worktrees");
        fs::create_dir(&dynamic_root).unwrap();
        let path = dynamic_root.join("draft");
        let mut options = git2::WorktreeAddOptions::new();
        options.reference(Some(&branch)).lock(true);
        repo.worktree("draft", &path, Some(&options)).unwrap();

        let repo = reconcile(&root.0, &BASE).unwrap();
        assert!(repo.find_worktree("build").is_err());
        let draft = repo.find_worktree("draft").unwrap();
        assert_eq!(draft.path(), path);
        assert_ne!(
            draft.is_locked().unwrap(),
            git2::WorktreeLockStatus::Unlocked
        );
    }

    #[test]
    fn test_reconcile_nested_orphan_checkout_blocks_parent_cleanup() {
        const MAIN: spec::Worktree = spec::Worktree {
            name: "main",
            path: "main",
            branch: "main",
        };
        const DB: spec::Worktree = spec::Worktree {
            name: "db",
            path: "main/db",
            branch: "db",
        };

        let root = Scratch::new();
        seed(&root.0, "main");
        let desired = spec::Repository {
            worktrees: &[DB, MAIN],
            ..BASE
        };
        reconcile(&root.0, &desired).unwrap();
        let repo = reconcile(&root.0, &desired).unwrap();
        let main = repo.find_worktree("main").unwrap();
        let db = repo.find_worktree("db").unwrap();
        assert_eq!(db.path(), main.path().join("db"));
        let checkout = git2::Repository::open(db.path()).unwrap();
        assert!(matches!(checkout.head(), Err(error) if error.code() == ErrorCode::UnbornBranch));
        assert_eq!(
            checkout
                .find_reference("HEAD")
                .unwrap()
                .symbolic_target()
                .unwrap(),
            Some("refs/heads/db")
        );

        let keep_db = spec::Repository {
            worktrees: &[DB],
            ..BASE
        };
        assert!(
            matches!(reconcile(&root.0, &keep_db), Err(error) if error.message().contains("containing a configured checkout"))
        );
        assert!(db.path().join(".git").is_file());

        assert!(
            matches!(reconcile(&root.0, &BASE), Err(error) if error.message().contains("nested checkout still exists"))
        );
        assert!(db.path().join(".git").is_file());

        let keep_main = spec::Repository {
            worktrees: &[MAIN],
            ..BASE
        };
        let repo = reconcile(&root.0, &keep_main).unwrap();
        assert!(repo.find_worktree("main").is_ok());
        assert!(!db.path().exists());

        let repo = reconcile(&root.0, &BASE).unwrap();
        assert!(repo.worktrees().unwrap().is_empty());
        assert!(!main.path().exists());
    }
}
