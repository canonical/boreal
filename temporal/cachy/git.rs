use std::{
    collections::HashSet,
    fs, io,
    path::{Component, Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
};

use enum_map::{Enum, EnumMap};
use git2::{Error, ErrorClass, ErrorCode};

pub mod spec {
    pub struct Remote {
        pub name: &'static str,
        pub url: &'static str,
        /// HTTPS login and Boreal secret name. The secret stores only the token.
        pub https_auth: Option<(&'static str, &'static str)>,
    }

    pub struct Worktree {
        pub name: &'static str,
        /// A relative path under `<cache>/<repo>-<uid>.worktrees`. Nested checkout
        /// paths must not be tracked by the enclosing checkout.
        pub path: &'static str,
        /// A local branch name. If absent, the checkout starts empty with an unborn HEAD.
        pub branch: &'static str,
    }

    impl Worktree {
        pub const fn new(branch: &'static str) -> Self {
            Self {
                name: branch,
                path: branch,
                branch,
            }
        }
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
        validate_https_auth(remote)?;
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
            Err(error) if error.code() == ErrorCode::NotFound => None,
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
                add_orphan_worktree(repo, spec.name, &path, spec.branch)?;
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

fn add_orphan_worktree(
    repo: &git2::Repository,
    name: &str,
    path: &Path,
    branch: &str,
) -> Result<git2::Worktree, Error> {
    if is_directory(&repo.path().join("worktrees").join(name))? || is_directory(path)? {
        return Err(Error::new(
            ErrorCode::Exists,
            ErrorClass::Worktree,
            "orphan worktree registration or path already exists",
        ));
    }
    let target = format!("refs/heads/{branch}");
    ensure_branch_available(repo, &target)?;
    match repo.find_reference(&target) {
        Err(error) if error.code() == ErrorCode::NotFound => {}
        Err(error) => return Err(error),
        Ok(_) => {
            return Err(Error::new(
                ErrorCode::Exists,
                ErrorClass::Reference,
                "orphan branch already exists",
            ));
        }
    }

    // libgit2 needs a commit to add the linked checkout. Repointing its HEAD
    // to the absent branch leaves the empty index and files as they are.
    let empty = repo.find_tree(repo.treebuilder(None)?.write()?)?;
    let identity = git2::Signature::new("Cachy", "cachy@example.invalid", &git2::Time::new(0, 0))?;
    let oid = repo.commit(
        None,
        &identity,
        &identity,
        "Cachy worktree bootstrap",
        &empty,
        &[],
    )?;
    let commit = repo.find_commit(oid)?;
    let mut temporary = bootstrap_branch(repo, &commit, branch)?;
    let result = (|| {
        let mut options = git2::WorktreeAddOptions::new();
        options.reference(Some(temporary.get()));
        let tree = repo.worktree(name, path, Some(&options))?;
        let checkout = git2::Repository::open_from_worktree(&tree)?;
        if let Err(error) = checkout.set_head(&target) {
            prune_worktree(&tree, Some(&checkout))?;
            return Err(error);
        }
        Ok(tree)
    })();

    // Branch::delete refuses deletion if a partial checkout still uses it.
    match (result, temporary.delete()) {
        (Ok(tree), Ok(())) => Ok(tree),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => Err(Error::new(
            error.code(),
            error.class(),
            format!(
                "{}; bootstrap branch cleanup failed: {}",
                error.message(),
                cleanup.message()
            ),
        )),
    }
}

fn bootstrap_branch<'repo>(
    repo: &'repo git2::Repository,
    commit: &git2::Commit<'_>,
    target: &str,
) -> Result<git2::Branch<'repo>, Error> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("cachy-bootstrap-{}-{id}", process::id());
        if name == target {
            continue;
        }
        match ensure_branch_available(repo, &format!("refs/heads/{name}")) {
            Ok(()) => {}
            Err(error) if error.code() == ErrorCode::Conflict => continue,
            Err(error) => return Err(error),
        }
        match repo.branch(&name, commit, false) {
            Err(error) if error.code() == ErrorCode::Exists => continue,
            result => return result,
        }
    }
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

impl<R: Repository> CacheManager<R> {
    /// Validate and reconcile the configured caches before scheduled maintenance.
    pub fn new_strict() -> Result<Self, Error> {
        Self::load(Path::new(CACHE_ROOT), reconcile)
    }

    /// Open initialized caches without fetching, reconciling, or pruning them.
    pub fn open() -> Result<Self, Error> {
        Self::load(Path::new(CACHE_ROOT), open_cache)
    }

    fn load(
        root: &Path,
        mut open: impl FnMut(&Path, &spec::Repository) -> Result<git2::Repository, Error>,
    ) -> Result<Self, Error> {
        let repos = EnumMap::try_from_fn(|key: R| open(root, key.spec()))?;
        Ok(Self { repos })
    }

    pub fn get_worktree(&self, key: R, name: &str) -> Result<git2::Worktree, Error> {
        if !is_component(name) {
            return Err(Error::new(
                ErrorCode::InvalidSpec,
                ErrorClass::Worktree,
                "invalid worktree name",
            ));
        }
        let tree = self.repos[key].find_worktree(name)?;
        tree.validate()?;
        Ok(tree)
    }

    /// Create a branch at `base`, or an unborn branch if `base` is `None`.
    /// A retry with the same worktree name and branch reopens it without resetting it.
    pub fn create_worktree(
        &mut self,
        key: R,
        name: &str,
        branch: &str,
        base: Option<git2::Oid>,
    ) -> Result<git2::Worktree, Error> {
        let reference = format!("refs/heads/{branch}");
        if !is_component(name)
            || name == ".git"
            || branch.starts_with('-')
            || branch.contains('\0')
            || !git2::Reference::is_valid_name(&reference)
            || key
                .spec()
                .worktrees
                .iter()
                .any(|tree| tree.name == name || tree.branch == branch)
        {
            return Err(Error::new(
                ErrorCode::InvalidSpec,
                ErrorClass::Worktree,
                "invalid or reserved dynamic worktree name or branch",
            ));
        }

        let repo = &self.repos[key];
        let root = checkout_root(repo.path(), ".dynamic-worktrees");
        let path = root.join(name);
        let root_exists = is_directory(&root)?;
        match repo.find_worktree(name) {
            Ok(tree) => {
                if tree.path() != path || !managed_directory(&root, &path)? {
                    return Err(Error::new(
                        ErrorCode::Conflict,
                        ErrorClass::Worktree,
                        "existing worktree is not at the requested dynamic path",
                    ));
                }
                let checkout = open_checkout(repo, &tree)?;
                if checkout.find_reference("HEAD")?.symbolic_target()? != Some(reference.as_str()) {
                    return Err(Error::new(
                        ErrorCode::Conflict,
                        ErrorClass::Worktree,
                        "existing dynamic worktree is on a different branch",
                    ));
                }
                return Ok(tree);
            }
            Err(error) if error.code() == ErrorCode::NotFound => {}
            Err(error) => return Err(error),
        }
        if managed_directory(&root, &path)? {
            return Err(Error::new(
                ErrorCode::Exists,
                ErrorClass::Worktree,
                "dynamic worktree path already exists",
            ));
        }
        if !root_exists {
            fs::create_dir(&root).map_err(wrap_error)?;
        }

        match base {
            Some(base) => {
                ensure_branch_available(repo, &reference)?;
                let commit = repo.find_commit(base)?;
                let branch = match repo.find_branch(branch, git2::BranchType::Local) {
                    Ok(existing) if existing.get().target() == Some(base) => existing,
                    Ok(_) => {
                        return Err(Error::new(
                            ErrorCode::Exists,
                            ErrorClass::Reference,
                            "branch already exists at a different commit",
                        ));
                    }
                    Err(error) if error.code() == ErrorCode::NotFound => {
                        repo.branch(branch, &commit, false)?
                    }
                    Err(error) => return Err(error),
                };
                let reference = branch.into_reference();
                let mut options = git2::WorktreeAddOptions::new();
                options.reference(Some(&reference));
                repo.worktree(name, &path, Some(&options))
            }
            None => add_orphan_worktree(repo, name, &path, branch),
        }
    }

    /// Push the checked-out branch without force and record its upstream.
    pub fn push_worktree(&mut self, key: R, name: &str, remote: &str) -> Result<(), Error> {
        if !is_component(name) {
            return Err(Error::new(
                ErrorCode::InvalidSpec,
                ErrorClass::Worktree,
                "invalid worktree name",
            ));
        }
        let spec = key
            .spec()
            .remotes
            .iter()
            .find(|spec| spec.name == remote)
            .ok_or_else(|| Error::new(ErrorCode::NotFound, ErrorClass::Config, "unknown remote"))?;
        let repo = &self.repos[key];
        let tree = repo.find_worktree(name)?;
        let checkout = open_checkout(repo, &tree)?;
        let head = checkout.head()?;
        if !head.is_branch() {
            return Err(Error::new(
                ErrorCode::Invalid,
                ErrorClass::Worktree,
                "cannot push a detached worktree",
            ));
        }
        let branch = head.name()?;
        let refspec = format!("{branch}:{branch}");
        let mut destination = find_remote(&checkout, spec)?;
        let config = checkout.config()?;
        let mut callbacks = remote_callbacks(&config, spec);
        callbacks.push_update_reference(|_, rejection| {
            if rejection.is_some() {
                return Err(Error::new(
                    ErrorCode::Conflict,
                    ErrorClass::Reference,
                    "remote rejected the branch update",
                ));
            }
            Ok(())
        });
        let mut options = git2::PushOptions::new();
        options.remote_callbacks(callbacks);
        if spec.https_auth.is_some() {
            options.follow_redirects(git2::RemoteRedirect::None);
        }
        destination
            .push(&[refspec], Some(&mut options))
            .map_err(|error| sanitize_remote_error(spec, error, "authenticated push failed"))?;

        let branch_config = format!("branch.{}", head.shorthand()?);
        let mut config = config.open_level(git2::ConfigLevel::Local)?;
        config.set_str(&format!("{branch_config}.remote"), remote)?;
        config.set_str(&format!("{branch_config}.merge"), branch)
    }

    /// Fetch each remote once and fast-forward clean worktrees with an upstream.
    /// Coordinate access to a shared cache across activities and worker processes.
    pub fn refresh(&mut self) -> Result<(), Error> {
        self.repos
            .iter()
            .try_for_each(|(key, repo)| refresh_repo(repo, key.spec().remotes))
    }
}

fn open_cache(root: &Path, spec: &spec::Repository) -> Result<git2::Repository, Error> {
    git2::Repository::open_bare(root.join(format!("{}-{}", spec.name, spec.uid)))
}

fn ensure_branch_available(repo: &git2::Repository, reference: &str) -> Result<(), Error> {
    let registrations = repo.path().join("worktrees");
    for name in repo.worktrees()?.iter() {
        let name = entry_name(name?)?;
        if !is_component(name) {
            return Err(Error::new(
                ErrorCode::Invalid,
                ErrorClass::Worktree,
                "invalid worktree registration name",
            ));
        }
        // An unborn branch has no ref yet, but its worktree's HEAD reserves it.
        let head = fs::read_to_string(registrations.join(name).join("HEAD")).map_err(wrap_error)?;
        if head.trim_end().strip_prefix("ref: ") == Some(reference) {
            return Err(Error::new(
                ErrorCode::Conflict,
                ErrorClass::Worktree,
                "branch is already checked out in another worktree",
            ));
        }
    }
    Ok(())
}

fn open_checkout(
    repo: &git2::Repository,
    tree: &git2::Worktree,
) -> Result<git2::Repository, Error> {
    tree.validate()?;
    let checkout = git2::Repository::open(tree.path())?;
    let name = entry_name(tree.name()?)?;
    if !checkout.is_worktree()
        || checkout.commondir() != repo.path()
        || checkout.path() != repo.path().join("worktrees").join(name)
    {
        return Err(Error::new(
            ErrorCode::Invalid,
            ErrorClass::Worktree,
            "checkout does not match its registration",
        ));
    }
    Ok(checkout)
}

fn refresh_repo(repo: &git2::Repository, remotes: &[spec::Remote]) -> Result<(), Error> {
    let config = repo.config()?;
    for spec in remotes {
        let mut remote = find_remote(repo, spec)?;
        let mut options = git2::FetchOptions::new();
        options.remote_callbacks(remote_callbacks(&config, spec));
        if spec.https_auth.is_some() {
            options.follow_redirects(git2::RemoteRedirect::None);
        }
        remote
            .fetch::<&str>(&[], Some(&mut options), None)
            .map_err(|error| sanitize_remote_error(spec, error, "authenticated fetch failed"))?;
    }
    let trees = repo
        .worktrees()?
        .iter()
        .map(|name| repo.find_worktree(entry_name(name?)?))
        .collect::<Result<Vec<_>, _>>()?;
    for tree in &trees {
        let checkout = open_checkout(repo, tree)?;
        let head = match checkout.head() {
            Ok(head) if head.is_branch() => head,
            Ok(_) => continue,
            Err(error) if error.code() == ErrorCode::UnbornBranch => continue,
            Err(error) => return Err(error),
        };
        let upstream = match checkout.branch_upstream_name(head.name()?) {
            Ok(name) => name,
            Err(error) if error.code() == ErrorCode::NotFound => continue,
            Err(error) => return Err(error),
        };
        let upstream = std::str::from_utf8(&upstream[..])?;
        let target = checkout.find_reference(upstream)?.peel_to_commit()?;
        let current = head.peel_to_commit()?;
        if current.id() == target.id() || checkout.graph_descendant_of(current.id(), target.id())? {
            continue;
        }
        if !checkout.graph_descendant_of(target.id(), current.id())? {
            return Err(Error::new(
                ErrorCode::NotFastForward,
                ErrorClass::Worktree,
                "worktree branch diverged from its upstream",
            ));
        }
        let nested = trees
            .iter()
            .filter_map(|other| other.path().strip_prefix(tree.path()).ok())
            .filter(|path| !path.as_os_str().is_empty())
            .collect::<Vec<_>>();
        let current_tree = current.tree()?;
        let target_tree = target.tree()?;
        for path in &nested {
            if tree_conflicts(&current_tree, path)? || tree_conflicts(&target_tree, path)? {
                return Err(Error::new(
                    ErrorCode::Conflict,
                    ErrorClass::Worktree,
                    "tracked path overlaps a nested checkout",
                ));
            }
        }

        let mut options = git2::StatusOptions::new();
        options
            .include_untracked(true)
            .include_ignored(true)
            .recurse_untracked_dirs(true)
            .recurse_ignored_dirs(true)
            .exclude_submodules(false);
        if checkout.state() != git2::RepositoryState::Clean
            || checkout.statuses(Some(&mut options))?.iter().any(|entry| {
                use std::os::unix::ffi::OsStrExt;
                let path = Path::new(std::ffi::OsStr::from_bytes(entry.path_bytes()));
                !matches!(entry.status(), git2::Status::WT_NEW | git2::Status::IGNORED)
                    || !nested.iter().any(|child| path.starts_with(child))
            })
        {
            return Err(Error::new(
                ErrorCode::Conflict,
                ErrorClass::Worktree,
                "refusing to update a dirty worktree",
            ));
        }
        let branch = head.name()?;
        let mut update = checkout.transaction()?;
        update.lock_ref(branch)?;
        if checkout.find_reference("HEAD")?.symbolic_target()? != Some(branch)
            || checkout.refname_to_id(branch)? != current.id()
        {
            return Err(Error::new(
                ErrorCode::Modified,
                ErrorClass::Worktree,
                "worktree HEAD changed during refresh",
            ));
        }
        // Move the branch only after the index and working directory update succeeds.
        update.set_target(branch, target.id(), None, "cachy: fast-forward")?;
        let mut options = git2::build::CheckoutBuilder::new();
        options.safe().overwrite_ignored(false);
        checkout.checkout_tree(target.as_object(), Some(&mut options))?;
        update.commit()?;
    }
    Ok(())
}

fn tree_conflicts(tree: &git2::Tree<'_>, nested: &Path) -> Result<bool, Error> {
    for path in nested
        .ancestors()
        .take_while(|path| !path.as_os_str().is_empty())
    {
        match tree.get_path(path) {
            Ok(entry) if path == nested || entry.kind() != Some(git2::ObjectType::Tree) => {
                return Ok(true);
            }
            Ok(_) => {}
            Err(error) if error.code() == ErrorCode::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn validate_https_auth(spec: &spec::Remote) -> Result<(), Error> {
    let Some((username, secret)) = spec.https_auth else {
        return Ok(());
    };
    if username.is_empty()
        || !username
            .bytes()
            .all(|ch| ch.is_ascii_graphic() && ch != b':')
        || secret.is_empty()
        || !url::Url::parse(spec.url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.as_str() == spec.url
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
    {
        return Err(Error::new(
            ErrorCode::InvalidSpec,
            ErrorClass::Config,
            "secret-backed remotes require a canonical HTTPS URL without credentials and a login and secret name",
        ));
    }
    Ok(())
}

fn find_remote<'repo>(
    repo: &'repo git2::Repository,
    spec: &spec::Remote,
) -> Result<git2::Remote<'repo>, Error> {
    validate_https_auth(spec)?;
    if spec.https_auth.is_some() && !cfg!(feature = "vault") {
        return Err(auth_error("secret-backed remotes require the vault build"));
    }
    let remote = repo.find_remote(spec.name).map_err(|error| {
        sanitize_remote_error(spec, error, "authenticated remote lookup failed")
    })?;
    if spec.https_auth.is_some()
        && (remote.url_bytes() != spec.url.as_bytes()
            || remote
                .pushurl_bytes()
                .is_some_and(|url| url != spec.url.as_bytes()))
    {
        return Err(auth_error(
            "Git remote does not match the configured HTTPS destination",
        ));
    }
    Ok(remote)
}

fn sanitize_remote_error(spec: &spec::Remote, error: Error, message: &str) -> Error {
    if spec.https_auth.is_some() {
        Error::new(error.code(), error.class(), message)
    } else {
        error
    }
}

fn auth_error(message: &str) -> Error {
    Error::new(ErrorCode::Auth, ErrorClass::Net, message)
}

fn remote_callbacks<'a>(
    config: &'a git2::Config,
    spec: &spec::Remote,
) -> git2::RemoteCallbacks<'a> {
    use git2::{Cred, CredentialType};

    let mut callbacks = git2::RemoteCallbacks::new();
    if let Some((username, secret)) = spec.https_auth {
        let endpoint = spec.url;
        let mut tried = false;
        callbacks.credentials(move |url, user, allowed| {
            if url != endpoint || user.is_some() || !allowed.is_user_pass_plaintext() || tried {
                return Err(auth_error("refusing unexpected Git credential challenge"));
            }
            tried = true;
            git_credential(username, secret)
        });
        return callbacks;
    }

    // Never execute config-supplied credential helpers in a process with vault access.
    if cfg!(feature = "vault") {
        return callbacks;
    }

    let mut tried = CredentialType::empty();
    callbacks.credentials(move |url, user, allowed| {
        for kind in [
            CredentialType::USERNAME,
            CredentialType::SSH_KEY,
            CredentialType::USER_PASS_PLAINTEXT,
        ] {
            if !allowed.contains(kind) || tried.contains(kind) {
                continue;
            }
            tried.insert(kind);
            if kind == CredentialType::USER_PASS_PLAINTEXT {
                return Cred::credential_helper(config, url, user);
            }
            if let Some(user) = user {
                return if kind == CredentialType::USERNAME {
                    Cred::username(user)
                } else {
                    Cred::ssh_key_from_agent(user)
                };
            }
        }
        Err(Error::new(
            ErrorCode::Auth,
            ErrorClass::Net,
            "no supported Git credential available",
        ))
    });
    callbacks
}

#[cfg(feature = "vault")]
fn git_credential(username: &str, secret: &str) -> Result<git2::Cred, Error> {
    let token = boreal_sdk::secret::SecretBytes::read(secret)
        .map_err(|_| auth_error("could not read Git token"))?;
    let token = token
        .expose_str()
        .map_err(|_| auth_error("invalid Git token"))?
        .trim_end_matches(['\r', '\n']);
    if token.is_empty() || !token.bytes().all(|ch| ch.is_ascii_graphic()) {
        return Err(auth_error("invalid Git token"));
    }
    git2::Cred::userpass_plaintext(username, token)
        .map_err(|_| auth_error("could not construct Git credential"))
}

#[cfg(not(feature = "vault"))]
fn git_credential(_: &str, _: &str) -> Result<git2::Cred, Error> {
    Err(auth_error("secret-backed remotes require the vault build"))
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
            https_auth: None,
        }],
        worktrees: &[],
    };
    const CHECKOUT: spec::Worktree = spec::Worktree {
        name: "build",
        path: "checkout",
        branch: "build",
    };

    #[derive(Clone, Copy, Enum)]
    enum Key {
        Example,
    }

    impl Repository for Key {
        fn spec(&self) -> &'static spec::Repository {
            &BASE
        }
    }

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
    fn test_https_binding_requires_a_credential_free_git_endpoint() {
        for (endpoint, valid) in [
            ("https://github.com/example/repo.git", true),
            ("https://git.launchpad.net/~example/+git/repo", true),
            ("http://github.com/example/repo.git", false),
            ("https://user:token@github.com/example/repo.git", false),
            ("https://github.com/example/repo.git?token=fixture", false),
            ("https://github.com/example/repo.git#fragment", false),
            ("https://github.com/elsewhere/../example/repo.git", false),
        ] {
            let spec = spec::Remote {
                name: "origin",
                url: endpoint,
                https_auth: Some(("fixture", "git-token")),
            };
            assert_eq!(validate_https_auth(&spec).is_ok(), valid, "{endpoint}");
        }
    }

    #[test]
    fn test_secret_bound_remote_rejects_rewrites_or_a_non_vault_build() {
        let root = Scratch::new();
        let repo = git2::Repository::init_bare(&root.0).unwrap();
        let spec = spec::Remote {
            name: "origin",
            url: "https://github.com/example/repo.git",
            https_auth: Some(("fixture", "git-token")),
        };
        repo.remote(spec.name, spec.url).unwrap();
        if !cfg!(feature = "vault") {
            let error = find_remote(&repo, &spec).err().unwrap();
            assert!(error.message().contains("require the vault build"));
            return;
        }

        assert!(find_remote(&repo, &spec).is_ok());
        let mut config = repo.config().unwrap();
        for key in ["insteadOf", "pushInsteadOf"] {
            let key = format!("url.https://elsewhere.invalid/.{key}");
            config.set_str(&key, "https://github.com/").unwrap();
            let error = find_remote(&repo, &spec).err().unwrap();
            assert_eq!(error.code(), ErrorCode::Auth);
            config.remove(&key).unwrap();
        }
        repo.remote_set_pushurl(spec.name, Some("https://github.com/example/other.git"))
            .unwrap();
        assert!(matches!(find_remote(&repo, &spec), Err(error) if error.code() == ErrorCode::Auth));
    }

    #[cfg(feature = "vault")]
    #[test]
    #[ignore = "requires the isolated HTTPS Git fixture and synthetic Boreal token"]
    fn test_vault_token_authenticates_fetch_and_push() {
        use std::sync::LazyLock;

        #[derive(Enum)]
        enum VaultFixture {
            Repo,
        }

        impl Repository for VaultFixture {
            fn spec(&self) -> &'static spec::Repository {
                static FIXTURE: LazyLock<spec::Repository> = LazyLock::new(|| {
                    let url = std::env::var("CACHY_TEST_HTTPS_URL").unwrap();
                    assert!(url.starts_with("https://127.0.0.1:"));
                    spec::Repository {
                        remotes: Box::leak(Box::new([spec::Remote {
                            name: "origin",
                            url: url.leak(),
                            https_auth: Some(("fixture", "cachy-test-token")),
                        }])),
                        ..BASE
                    }
                });
                &FIXTURE
            }
        }

        let root = Scratch::new();
        let mut manager = CacheManager::<VaultFixture>::load(&root.0, reconcile).unwrap();
        let worktree = manager
            .create_worktree(VaultFixture::Repo, "draft", "topic/draft", None)
            .unwrap();
        let checkout = git2::Repository::open(worktree.path()).unwrap();
        let identity = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        let tree = checkout
            .find_tree(checkout.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let oid = checkout
            .commit(Some("HEAD"), &identity, &identity, "fixture", &tree, &[])
            .unwrap();
        manager
            .push_worktree(VaultFixture::Repo, "draft", "origin")
            .unwrap();
        assert_eq!(
            checkout
                .config()
                .unwrap()
                .get_string("branch.topic/draft.remote")
                .unwrap(),
            "origin"
        );
        let tracking = "refs/remotes/origin/topic/draft";
        checkout.find_reference(tracking).unwrap().delete().unwrap();
        manager.refresh().unwrap();
        assert_eq!(checkout.refname_to_id(tracking).unwrap(), oid);
        let expected = VaultFixture::Repo.spec().remotes[0].url;
        assert_eq!(
            checkout.find_remote("origin").unwrap().url().unwrap(),
            expected
        );
        assert!(
            !fs::read_to_string(checkout.commondir().join("config"))
                .unwrap()
                .contains("fixture-test-token")
        );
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
                    https_auth: None,
                },
                spec::Remote {
                    name: "backup",
                    url: "file:///backup",
                    https_auth: None,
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

    #[test]
    fn test_reconcile_orphan_on_empty_repo_has_no_bootstrap_branch_or_parent() {
        let root = Scratch::new();
        let spec = spec::Repository {
            worktrees: &[spec::Worktree {
                name: "db",
                path: "scratch",
                branch: "database",
            }],
            ..BASE
        };
        let repo = reconcile(&root.0, &spec).unwrap();
        let tree = repo.find_worktree("db").unwrap();
        assert_eq!(tree.path().file_name().unwrap(), "scratch");
        let checkout = open_checkout(&repo, &tree).unwrap();
        assert_eq!(
            checkout
                .find_reference("HEAD")
                .unwrap()
                .symbolic_target()
                .unwrap(),
            Some("refs/heads/database")
        );
        assert!(matches!(checkout.head(), Err(error) if error.code() == ErrorCode::UnbornBranch));
        assert!(repo.branches(None).unwrap().next().is_none());
        assert!(checkout.index().unwrap().is_empty());
        assert_eq!(fs::read_dir(tree.path()).unwrap().count(), 1);

        let identity = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        let empty = checkout
            .find_tree(checkout.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let first = checkout
            .commit(
                Some("HEAD"),
                &identity,
                &identity,
                "first commit",
                &empty,
                &[],
            )
            .unwrap();
        assert_eq!(repo.refname_to_id("refs/heads/database").unwrap(), first);
        assert_eq!(repo.find_commit(first).unwrap().parent_count(), 0);
    }

    fn advance(remote: &git2::Repository, branch: &str, path: &str) -> git2::Oid {
        let parent = remote
            .find_reference(branch)
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let mut builder = remote.treebuilder(Some(&parent.tree().unwrap())).unwrap();
        let blob = remote.blob(b"upstream update").unwrap();
        builder.insert(path, blob, 0o100644).unwrap();
        let tree = remote.find_tree(builder.write().unwrap()).unwrap();
        let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        remote
            .commit(
                Some(branch),
                &signature,
                &signature,
                "upstream update",
                &tree,
                &[&parent],
            )
            .unwrap()
    }

    #[test]
    fn test_open_skips_reconciliation_and_dynamic_create_survives_reload() {
        let root = Scratch::new();
        assert!(CacheManager::<Key>::load(&root.0, open_cache).is_err());
        seed(&root.0, "build");
        let spec = spec::Repository {
            worktrees: &[CHECKOUT],
            ..BASE
        };
        let repo = reconcile(&root.0, &spec).unwrap();
        let base = repo.refname_to_id("refs/heads/build").unwrap();
        let mut manager = CacheManager::<Key>::load(&root.0, open_cache).unwrap();
        assert!(manager.get_worktree(Key::Example, "build").is_ok());
        let draft = manager
            .create_worktree(Key::Example, "draft", "topic/draft", Some(base))
            .unwrap();
        let path = draft.path();
        let checkout = git2::Repository::open(path).unwrap();
        let parent = checkout.find_commit(base).unwrap();
        let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        let published = checkout
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                "publish",
                &parent.tree().unwrap(),
                &[&parent],
            )
            .unwrap();

        let orphan = manager
            .create_worktree(Key::Example, "empty", "topic/empty", None)
            .unwrap();
        assert!(
            matches!(manager.create_worktree(Key::Example, "duplicate", "topic/empty", Some(base)), Err(error) if error.code() == ErrorCode::Conflict)
        );
        let empty = git2::Repository::open(orphan.path()).unwrap();
        assert!(matches!(empty.head(), Err(error) if error.code() == ErrorCode::UnbornBranch));

        let remote_path = root.0.join("remote.git");
        let remote = git2::Repository::init_bare(&remote_path).unwrap();
        repo.remote_set_url("origin", remote_path.to_str().unwrap())
            .unwrap();
        manager
            .push_worktree(Key::Example, "draft", "origin")
            .unwrap();
        assert_eq!(
            remote.refname_to_id("refs/heads/topic/draft").unwrap(),
            published
        );

        let next = advance(&remote, "refs/heads/topic/draft", "updated");
        assert!(
            manager
                .push_worktree(Key::Example, "draft", "origin")
                .is_err()
        );
        assert_eq!(
            remote.refname_to_id("refs/heads/topic/draft").unwrap(),
            next
        );
        fs::write(path.join("draft-file"), "not committed").unwrap();
        let error = manager.refresh().unwrap_err();
        assert_eq!(error.code(), ErrorCode::Conflict);
        assert_eq!(checkout.head().unwrap().target(), Some(published));
        fs::remove_file(path.join("draft-file")).unwrap();
        manager.refresh().unwrap();
        assert_eq!(checkout.head().unwrap().target(), Some(next));
        assert_eq!(fs::read(path.join("updated")).unwrap(), b"upstream update");

        let mut manager = CacheManager::<Key>::load(&root.0, reconcile).unwrap();
        assert!(manager.get_worktree(Key::Example, "build").is_err());
        let reopened = manager
            .create_worktree(Key::Example, "draft", "topic/draft", Some(base))
            .unwrap();
        assert_eq!(reopened.path(), path);
        assert_eq!(checkout.head().unwrap().target(), Some(next));
    }

    #[test]
    fn test_refresh_keeps_nested_checkout_and_rejects_upstream_path_collision() {
        let root = Scratch::new();
        seed(&root.0, "main");
        let spec = spec::Repository {
            worktrees: &[
                spec::Worktree {
                    name: "main",
                    path: "main",
                    branch: "main",
                },
                spec::Worktree {
                    name: "db",
                    path: "main/db",
                    branch: "db",
                },
            ],
            ..BASE
        };
        let repo = reconcile(&root.0, &spec).unwrap();
        let remote_path = root.0.join("remote.git");
        let remote = git2::Repository::init_bare(&remote_path).unwrap();
        repo.remote_set_url("origin", remote_path.to_str().unwrap())
            .unwrap();
        let mut manager = CacheManager::<Key>::load(&root.0, open_cache).unwrap();
        manager
            .push_worktree(Key::Example, "main", "origin")
            .unwrap();
        let db = manager.get_worktree(Key::Example, "db").unwrap();
        fs::write(db.path().join("draft"), "keep this").unwrap();
        let main = manager.get_worktree(Key::Example, "main").unwrap();
        let checkout = git2::Repository::open(main.path()).unwrap();

        let safe = advance(&remote, "refs/heads/main", "updated");
        manager.refresh().unwrap();
        assert_eq!(checkout.head().unwrap().target(), Some(safe));
        advance(&remote, "refs/heads/main", "db");
        let error = manager.refresh().unwrap_err();
        assert_eq!(error.code(), ErrorCode::Conflict);
        assert!(error.message().contains("overlaps a nested checkout"));
        assert_eq!(checkout.head().unwrap().target(), Some(safe));
        assert_eq!(fs::read(db.path().join("draft")).unwrap(), b"keep this");
    }
}
