mod git;
#[cfg(any(feature = "vault", test))]
#[allow(dead_code)] // Nothing stages credentials until the download activities are wired up.
mod staged_secret;

mod activities {
    use std::sync::Arc;
    use enum_map::Enum;
    use crate::git::{
        spec,
        Repository,
        CacheManager,
    };
    use temporalio_macros::activities;
    use temporalio_sdk::activities::{ActivityContext, ActivityError};

    #[derive(Enum, Copy, Clone)]
    enum RepoKey {
        ProjectBook,
    }

    const PROJECT_BOOK_SPEC: spec::Repository = spec::Repository {
        uid: "7aa2cf08-4e01-45b3-934b-26b1da2a6757",
        name: "project-book",
        remotes: &[
            spec::Remote {
                name: "origin",
                url: "https://github.com/canonical/oem-project-book.git",
                https_auth: Some(("pseudocc", "cachy-github-token")),
            }
        ],
        worktrees: &[
            spec::Worktree::new("sutton")
        ],
    };

    impl Repository for RepoKey {
        fn spec(&self) -> &'static spec::Repository {
            match self {
                RepoKey::ProjectBook => &PROJECT_BOOK_SPEC,
            }
        }
    }
}
