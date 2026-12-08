//! Review location — which working tree of the repository one review runs in.
//!
//! A repository can have several working trees: the main checkout, and every
//! tree `git worktree add` made. The trees share one object store and each has
//! its own `HEAD`, its own files, its own ignore files and its own project
//! validators. The MCP server is started one time, in one of those trees, and
//! that tree is the session root. A caller that works in ANOTHER tree of the
//! same repository names it, and [`locate_review`] moves the review there:
//! the returned root is that tree's top level, and the returned scope is
//! relative to it. Every later stage takes that root, so git commands and file
//! reads for the call run in the tree the caller named.
//!
//! The containment contract stays: a path that is in no working tree of the
//! session's repository is refused with the same "escapes the repository root"
//! error [`confine_to_repo`](super::resolve::confine_to_repo) raises.

use std::path::{Path, PathBuf};

use crate::error::AvpError;

use super::resolve::{normalize_lexically, path_escapes_repo_root};
use super::Scope;

/// The glob metacharacters that end the literal folder prefix of a pattern.
const GLOB_METACHARACTERS: [char; 3] = ['*', '?', '['];

/// Where one review runs: the working tree's top level, and the scope written
/// relative to that top level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewLocation {
    /// The top level of the working tree the review resolves against.
    root: PathBuf,
    /// The scope, with any path in it relative to [`root`](Self::root).
    scope: Scope,
}

impl ReviewLocation {
    /// The top level of the working tree the review resolves against.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The scope, with any path in it relative to [`root`](Self::root).
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// Split the location into its root and its scope.
    pub fn into_parts(self) -> (PathBuf, Scope) {
        (self.root, self.scope)
    }
}

/// Find the working tree a review call runs in, and rewrite its scope relative
/// to that tree.
///
/// `session_root` is the top level of the tree the session started in. `root`
/// is the caller's optional folder inside the tree to review: absolute, or
/// relative to `session_root`. `scope` is the scope as the caller wrote it.
///
/// - No `root`, and a [`Scope::Working`] or [`Scope::Sha`] scope: the review
///   runs in `session_root`, unchanged.
/// - A `root`: the review runs in the working tree that contains it.
/// - A [`Scope::File`] or [`Scope::Glob`] scope: a relative path is joined
///   onto the tree chosen so far, and an absolute path is taken as written.
///   The review then runs in the working tree that contains that path. Thus a
///   path inside a worktree that lies INSIDE the session's tree reviews in the
///   inner worktree, never as an untracked file of the outer tree.
///
/// # Errors
///
/// [`AvpError::Validator`] ("escapes the repository root", with the path as
/// the caller wrote it) when `root` or the scope's path is in no working tree
/// of the session's repository. [`AvpError::Context`] when `session_root` is
/// not in a git repository, or a path cannot be resolved on disk.
pub fn locate_review(
    session_root: &Path,
    root: Option<&str>,
    scope: Scope,
) -> Result<ReviewLocation, AvpError> {
    let base = match root {
        Some(named) => {
            let session = SessionRepository::open(session_root)?;
            let folder = resolve_on_disk(&absolute_from(session_root, named))?;
            session.worktree_root(&folder, named)?
        }
        None => session_root.to_path_buf(),
    };

    match scope {
        Scope::Working | Scope::Sha(_) => Ok(ReviewLocation { root: base, scope }),
        Scope::File(path) => {
            let session = SessionRepository::open(session_root)?;
            let (root, relative) = locate_file(&session, &base, &path)?;
            Ok(ReviewLocation {
                root,
                scope: Scope::File(relative),
            })
        }
        Scope::Glob(pattern) => {
            let session = SessionRepository::open(session_root)?;
            let (root, relative) = locate_glob(&session, &base, &pattern)?;
            Ok(ReviewLocation {
                root,
                scope: Scope::Glob(relative),
            })
        }
    }
}

/// The identity of the session's repository, and the session's own tree.
///
/// Every working tree of one repository shares one common git directory (what
/// `git rev-parse --git-common-dir` prints). That directory is the identity
/// this type compares: a folder is in the repository when the git repository
/// that contains it has the same common directory.
struct SessionRepository {
    /// The session root as the caller gave it.
    session_root: PathBuf,
    /// The session root with symlinks resolved.
    real_session_root: PathBuf,
    /// The repository's common git directory with symlinks resolved.
    common_dir: PathBuf,
}

impl SessionRepository {
    /// Open the repository that contains `session_root`.
    fn open(session_root: &Path) -> Result<Self, AvpError> {
        let repo = git2::Repository::discover(session_root).map_err(|e| {
            AvpError::Context(format!(
                "failed to open git repo at {}: {e}",
                session_root.display()
            ))
        })?;
        Ok(Self {
            session_root: session_root.to_path_buf(),
            real_session_root: canonicalize(session_root)?,
            common_dir: canonicalize(repo.commondir())?,
        })
    }

    /// The top level of the working tree that contains `folder`.
    ///
    /// `folder` has its symlinks resolved already (see [`resolve_on_disk`]),
    /// so a link inside the repository that points outside it is judged by
    /// where it really leads. `named` is the path as the caller wrote it; the
    /// refusal carries it in full.
    ///
    /// The session's own tree comes back as the session root exactly as the
    /// caller gave it, so a review with no worktree in play sees the same root
    /// it saw before this stage existed.
    fn worktree_root(&self, folder: &Path, named: &str) -> Result<PathBuf, AvpError> {
        let existing = folder
            .ancestors()
            .find(|ancestor| ancestor.exists())
            .ok_or_else(|| path_escapes_repo_root(named))?;
        let repo =
            git2::Repository::discover(existing).map_err(|_| path_escapes_repo_root(named))?;
        if canonicalize(repo.commondir())? != self.common_dir {
            return Err(path_escapes_repo_root(named));
        }
        let top_level = repo
            .workdir()
            .ok_or_else(|| path_escapes_repo_root(named))?;
        let top_level = canonicalize(top_level)?;
        if !folder.starts_with(&top_level) {
            return Err(path_escapes_repo_root(named));
        }
        if top_level == self.real_session_root {
            Ok(self.session_root.clone())
        } else {
            Ok(top_level)
        }
    }
}

/// Locate a single-file scope: the working tree that contains the file, and
/// the file's path relative to that tree.
///
/// The FOLDER of the file has its symlinks resolved; the file name stays as
/// written. [`confine_to_repo`](super::resolve::confine_to_repo) judges the
/// file itself later, so a file that is a link to somewhere outside the tree
/// is still refused there.
fn locate_file(
    session: &SessionRepository,
    base: &Path,
    path: &str,
) -> Result<(PathBuf, String), AvpError> {
    let target = absolute_from(base, path);
    let (folder, name) = if target.is_dir() {
        (target.as_path(), None)
    } else {
        match (target.parent(), target.file_name()) {
            (Some(parent), Some(name)) => (parent, Some(name)),
            _ => return Err(path_escapes_repo_root(path)),
        }
    };
    let folder = resolve_on_disk(folder)?;
    let root = session.worktree_root(&folder, path)?;
    let mut relative = relative_to(&root, &folder, path)?;
    if let Some(name) = name {
        relative.push(name);
    }
    Ok((root, path_text(&relative)))
}

/// Locate a glob scope: the working tree that contains the pattern's literal
/// folder prefix, and the pattern relative to that tree.
///
/// A relative pattern with no literal folder prefix (`**/*.rs`) names files of
/// the tree chosen so far and passes through unchanged.
fn locate_glob(
    session: &SessionRepository,
    base: &Path,
    pattern: &str,
) -> Result<(PathBuf, String), AvpError> {
    let (prefix, rest) = split_literal_prefix(pattern);
    if prefix.is_empty() {
        return Ok((base.to_path_buf(), pattern.to_string()));
    }
    let folder = resolve_on_disk(&absolute_from(base, prefix))?;
    let root = session.worktree_root(&folder, pattern)?;
    let relative = relative_to(&root, &folder, pattern)?;
    let relative = if relative.as_os_str().is_empty() {
        rest.to_string()
    } else {
        format!("{}/{rest}", path_text(&relative))
    };
    Ok((root, relative))
}

/// Split a glob pattern into its literal folder prefix and the rest.
///
/// The prefix is every leading `/`-separated component that has no glob
/// metacharacter, with its trailing `/`. `/a/b/**/*.rs` splits into `/a/b/`
/// and `**/*.rs`; `**/*.rs` splits into the empty prefix and itself.
fn split_literal_prefix(pattern: &str) -> (&str, &str) {
    let mut end = 0;
    for component in pattern.split_inclusive('/') {
        if component.contains(GLOB_METACHARACTERS) || !component.ends_with('/') {
            break;
        }
        end += component.len();
    }
    pattern.split_at(end)
}

/// `path` as an absolute, lexically normalized path: taken as written when it
/// is absolute, else joined onto `base`.
fn absolute_from(base: &Path, path: &str) -> PathBuf {
    normalize_lexically(&base.join(path))
}

/// Resolve the symlinks of an absolute path whose tail may not exist yet.
///
/// The nearest ancestor that exists is canonicalized, and the components
/// below it are appended as written. A review can name a file that is gone
/// from the working tree, so the whole path cannot be canonicalized.
fn resolve_on_disk(path: &Path) -> Result<PathBuf, AvpError> {
    let Some(existing) = path.ancestors().find(|ancestor| ancestor.exists()) else {
        return Ok(path.to_path_buf());
    };
    let mut resolved = canonicalize(existing)?;
    if let Ok(tail) = path.strip_prefix(existing) {
        resolved.push(tail);
    }
    Ok(resolved)
}

/// `folder` relative to the working-tree top level `root`.
///
/// `root` can be the session root as the caller gave it, so both sides are
/// compared with their symlinks resolved.
fn relative_to(root: &Path, folder: &Path, named: &str) -> Result<PathBuf, AvpError> {
    let real_root = canonicalize(root)?;
    folder
        .strip_prefix(&real_root)
        .map(Path::to_path_buf)
        .map_err(|_| path_escapes_repo_root(named))
}

/// Canonicalize a path that must exist, mapping failure to
/// [`AvpError::Context`] with the full path.
fn canonicalize(path: &Path) -> Result<PathBuf, AvpError> {
    path.canonicalize()
        .map_err(|e| AvpError::Context(format!("failed to resolve path {}: {e}", path.display())))
}

/// A relative path as the `/`-separated text every scope carries.
fn path_text(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
