pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Package \"{name}\" not found on {registry}")]
    PackageNotFound { name: String, registry: String },

    #[error("{0}")]
    VersionNotFound(String),

    #[error("{0}")]
    NoRepoUrl(String),

    #[error(
        "Could not read {url}. Check that it exists. For a private repo, set GITHUB_TOKEN, \
         GITLAB_TOKEN or BITBUCKET_TOKEN.\n{reason}"
    )]
    RepoUnreachable { url: String, reason: String },

    #[error("Invalid repository format: {0}")]
    InvalidRepoSpec(String),

    #[error("{0}")]
    Git(String),

    #[error("{0}")]
    CloneFailed(String),

    #[error("Could not determine home directory. Set the OPENSRC_HOME environment variable.")]
    HomeDirNotFound,

    #[error("Failed to fetch {context}: {status}")]
    HttpStatus { context: String, status: String },

    #[error("{0}")]
    Other(String),

    #[error(transparent)]
    Http(#[from] reqwest::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
