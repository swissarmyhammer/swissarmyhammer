//! Review-location tests: a review of a path or a scope inside a git worktree
//! of the session's repository resolves against THAT worktree, and a path in
//! no working tree of the repository is still refused.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::*;

use crate::review::test_support::TestRepo;

/// The file every fixture repository commits first, in the main tree.
const BASE_FILE: &str = "src/lib.rs";
/// [`BASE_FILE`]'s content in the main tree's first commit.
const BASE_CONTENT: &str = "pub fn base() {}\n";
/// The file committed ONLY in the lane worktree.
const LANE_FILE: &str = "src/lane.rs";
/// [`LANE_FILE`]'s committed content.
const LANE_CONTENT: &str = "pub fn lane_only() {}\n";

/// A worktree made with `git worktree add`, on its own new branch.
struct Lane {
    /// The worktree's top level, with symlinks resolved.
    root: PathBuf,
    /// The worktree opened as a repository, for commits on its own `HEAD`.
    repo: git2::Repository,
}

impl Lane {
    /// Run `git worktree add -b <branch> <path>` from `main`, the same command
    /// a session uses to make a lane.
    fn add(main: &Path, path: &Path, branch: &str) -> Self {
        let output = Command::new("git")
            .arg("-C")
            .arg(main)
            .args(["worktree", "add", "-b", branch])
            .arg(path)
            .output()
            .expect("git must be on PATH");
        assert!(
            output.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Self {
            root: path.canonicalize().unwrap(),
            repo: git2::Repository::open(path).unwrap(),
        }
    }

    /// Write a file into the worktree (no staging).
    fn write(&self, rel: &str, content: &str) {
        let full = self.root.join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, content).unwrap();
    }

    /// Stage everything and commit on the worktree's own `HEAD`.
    fn commit(&self, message: &str) {
        let mut index = self.repo.index().unwrap();
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let tree = self.repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let parent = self.repo.head().unwrap().peel_to_commit().unwrap();
        self.repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &[&parent])
            .unwrap();
    }
}

/// A repository with one commit in its main tree, and a lane worktree that
/// carries one more commit adding [`LANE_FILE`]. The main tree never has that
/// file, in its `HEAD` or on disk.
struct Fixture {
    /// The main checkout — the session root.
    main: TestRepo,
    /// The lane worktree.
    lane: Lane,
    /// The folder that holds a worktree made BESIDE the repository.
    _beside: Option<tempfile::TempDir>,
}

impl Fixture {
    /// The lane worktree BESIDE the repository, in a folder of its own.
    fn beside() -> Self {
        let main = committed_main();
        let holder = tempfile::TempDir::new().unwrap();
        let lane = Lane::add(main.path(), &holder.path().join("lane"), "lane/beside");
        Self::with_lane_commit(main, lane, Some(holder))
    }

    /// The lane worktree INSIDE the repository, under `.claude/worktrees/`.
    fn inside() -> Self {
        let main = committed_main();
        let path = main.path().join(INSIDE_LANE);
        let lane = Lane::add(main.path(), &path, "lane/inside");
        Self::with_lane_commit(main, lane, None)
    }

    /// Commit [`LANE_FILE`] in the lane only.
    fn with_lane_commit(main: TestRepo, lane: Lane, beside: Option<tempfile::TempDir>) -> Self {
        lane.write(LANE_FILE, LANE_CONTENT);
        lane.commit("add the lane file");
        assert!(
            !main.path().join(LANE_FILE).exists(),
            "the fixture's main tree must not have the lane file"
        );
        Self {
            main,
            lane,
            _beside: beside,
        }
    }

    /// The lane file's absolute path, as a session names it.
    fn lane_file(&self) -> String {
        self.lane
            .root
            .join(LANE_FILE)
            .to_string_lossy()
            .into_owned()
    }

    /// The lane worktree's top level, as a session names it.
    fn lane_root(&self) -> String {
        self.lane.root.to_string_lossy().into_owned()
    }
}

/// Where the inside-the-repository lane lives, relative to the main tree.
const INSIDE_LANE: &str = ".claude/worktrees/lane";

/// A main tree with [`BASE_FILE`] committed.
fn committed_main() -> TestRepo {
    let main = TestRepo::new();
    main.write(BASE_FILE, BASE_CONTENT);
    main.commit("initial");
    main
}

/// Locate `scope` from the fixture's main tree and resolve its files in the
/// located working tree — the two steps a review call runs.
fn locate_and_resolve(
    fixture: &Fixture,
    root: Option<&str>,
    scope: Scope,
) -> (ReviewLocation, ScopeFiles) {
    let location = locate_review(fixture.main.path(), root, scope).expect("the scope must locate");
    let files = resolve_scope_files(location.scope(), location.root())
        .expect("the located scope must resolve");
    (location, files)
}

/// Assert `result` is the "escapes the repository root" refusal and names the
/// path in full as the caller wrote it.
fn assert_refused(result: Result<ReviewLocation, AvpError>, named: &str) {
    match result {
        Err(AvpError::Validator { message, .. }) => {
            assert!(
                message.contains(named),
                "the refusal must carry the full path: {message}"
            );
            assert!(
                message.contains("escapes the repository root"),
                "the refusal must explain the escape: {message}"
            );
        }
        other => panic!("a path outside every worktree must be refused, got: {other:?}"),
    }
}

// ---- (a) a file named by path inside a worktree ----------------------

/// A file that is new in a lane commit, named by its absolute path in a
/// worktree BESIDE the repository, locates in that worktree and reads.
#[test]
fn file_scope_reads_a_lane_file_in_a_worktree_beside_the_repository() {
    let fixture = Fixture::beside();

    let (location, files) = locate_and_resolve(&fixture, None, Scope::File(fixture.lane_file()));

    assert_eq!(location.root(), fixture.lane.root);
    assert_eq!(location.scope(), &Scope::File(LANE_FILE.to_string()));
    assert_eq!(files.resolved.files, vec![LANE_FILE.to_string()]);
    assert_eq!(
        files
            .resolved
            .after_content
            .get(LANE_FILE)
            .map(String::as_str),
        Some(LANE_CONTENT)
    );
}

/// The same for a worktree INSIDE the repository, named by absolute path and
/// by a path relative to the main tree: both review in the inner worktree.
#[test]
fn file_scope_reads_a_lane_file_in_a_worktree_inside_the_repository() {
    let fixture = Fixture::inside();

    for named in [fixture.lane_file(), format!("{INSIDE_LANE}/{LANE_FILE}")] {
        let (location, files) = locate_and_resolve(&fixture, None, Scope::File(named.clone()));

        assert_eq!(location.root(), fixture.lane.root, "root for {named}");
        assert_eq!(location.scope(), &Scope::File(LANE_FILE.to_string()));
        assert_eq!(
            files
                .resolved
                .after_content
                .get(LANE_FILE)
                .map(String::as_str),
            Some(LANE_CONTENT),
            "content for {named}"
        );
    }
}

/// A glob with a literal folder prefix inside a worktree locates in that
/// worktree and matches the worktree's tracked files.
#[test]
fn glob_scope_matches_the_tracked_files_of_the_worktree_it_names() {
    let fixture = Fixture::beside();
    let pattern = format!("{}/src/*.rs", fixture.lane_root());

    let (location, files) = locate_and_resolve(&fixture, None, Scope::Glob(pattern));

    assert_eq!(location.root(), fixture.lane.root);
    assert_eq!(location.scope(), &Scope::Glob("src/*.rs".to_string()));
    assert_eq!(
        files.resolved.files,
        vec![LANE_FILE.to_string(), BASE_FILE.to_string()]
    );
}

/// A path in the session's own tree keeps the session root exactly as given
/// and its scope as written — nothing changes when no worktree is in play.
#[test]
fn file_scope_in_the_session_tree_keeps_the_session_root() {
    let fixture = Fixture::beside();

    let location = locate_review(
        fixture.main.path(),
        None,
        Scope::File(BASE_FILE.to_string()),
    )
    .unwrap();

    assert_eq!(location.root(), fixture.main.path());
    assert_eq!(location.scope(), &Scope::File(BASE_FILE.to_string()));
}

/// With no `root`, a working or sha scope stays in the session's tree.
#[test]
fn working_and_sha_scopes_default_to_the_session_tree() {
    let fixture = Fixture::beside();

    for scope in [Scope::Working, Scope::Sha("HEAD".to_string())] {
        let location = locate_review(fixture.main.path(), None, scope.clone()).unwrap();
        assert_eq!(location.root(), fixture.main.path());
        assert_eq!(location.scope(), &scope);
    }
}

// ---- (b) working and sha scopes with the worktree as root ------------

/// `review sha HEAD~1..HEAD` with `root` in a worktree resolves `HEAD` to the
/// LANE's head: it lists the file the lane commit added and reads the lane's
/// content. The main tree has one commit, so the same range has no `HEAD~1`
/// there.
#[test]
fn sha_scope_with_a_worktree_root_resolves_the_lane_head() {
    for fixture in [Fixture::beside(), Fixture::inside()] {
        let range = Scope::Sha("HEAD~1..HEAD".to_string());

        let (location, files) =
            locate_and_resolve(&fixture, Some(&fixture.lane_root()), range.clone());

        assert_eq!(location.root(), fixture.lane.root);
        assert_eq!(files.resolved.files, vec![LANE_FILE.to_string()]);
        assert_eq!(
            files
                .resolved
                .after_content
                .get(LANE_FILE)
                .map(String::as_str),
            Some(LANE_CONTENT)
        );
        assert!(
            resolve_scope_files(&range, fixture.main.path()).is_err(),
            "the main tree has no HEAD~1, so the range must not resolve there"
        );
    }
}

/// `review working` with `root` in a worktree lists the worktree's
/// uncommitted change and reads the worktree's content. The main tree holds a
/// DIFFERENT uncommitted edit to another file; it never enters the scope.
#[test]
fn working_scope_with_a_worktree_root_reads_the_worktree_content() {
    for fixture in [Fixture::beside(), Fixture::inside()] {
        let lane_edit = "pub fn lane_only() {}\npub fn lane_edit() {}\n";
        fixture.lane.write(LANE_FILE, lane_edit);
        fixture
            .main
            .write(BASE_FILE, "pub fn base() {}\npub fn main_edit() {}\n");

        // A folder BELOW the top level names the same worktree.
        let below = fixture.lane.root.join("src");
        let (location, files) =
            locate_and_resolve(&fixture, Some(&below.to_string_lossy()), Scope::Working);

        assert_eq!(location.root(), fixture.lane.root);
        assert_eq!(files.resolved.files, vec![LANE_FILE.to_string()]);
        assert_eq!(
            files
                .resolved
                .after_content
                .get(LANE_FILE)
                .map(String::as_str),
            Some(lane_edit)
        );
    }
}

/// A relative `path` given with a `root` is relative to that worktree's top
/// level.
#[test]
fn file_scope_with_a_worktree_root_takes_a_path_relative_to_the_worktree() {
    let fixture = Fixture::beside();

    let (location, files) = locate_and_resolve(
        &fixture,
        Some(&fixture.lane_root()),
        Scope::File(LANE_FILE.to_string()),
    );

    assert_eq!(location.root(), fixture.lane.root);
    assert_eq!(
        files
            .resolved
            .after_content
            .get(LANE_FILE)
            .map(String::as_str),
        Some(LANE_CONTENT)
    );
}

// ---- (c) a path outside every worktree is refused --------------------

/// A file in a folder that is no git repository at all is refused.
#[test]
fn file_scope_outside_every_worktree_is_refused() {
    let fixture = Fixture::beside();
    let outside = tempfile::TempDir::new().unwrap();
    let secret = outside.path().join("secret.rs");
    std::fs::write(&secret, "TOP SECRET").unwrap();
    let named = secret.to_string_lossy().into_owned();

    let result = locate_review(fixture.main.path(), None, Scope::File(named.clone()));

    assert_refused(result, &named);
}

/// A file in ANOTHER git repository is refused: being in a repository is not
/// enough, it must be the session's repository.
#[test]
fn file_scope_in_another_repository_is_refused() {
    let fixture = Fixture::beside();
    let other = committed_main();
    let named = other.path().join(BASE_FILE).to_string_lossy().into_owned();

    let result = locate_review(fixture.main.path(), None, Scope::File(named.clone()));

    assert_refused(result, &named);
}

/// A `..` climb out of the session tree to a folder in no worktree is refused,
/// with the path as the caller wrote it.
#[test]
fn file_scope_climbing_out_of_the_session_tree_is_refused() {
    let fixture = Fixture::beside();
    let named = "../outside/secret.rs";

    let result = locate_review(fixture.main.path(), None, Scope::File(named.to_string()));

    assert_refused(result, named);
}

/// A `root` outside every worktree is refused for every scope, and so is a
/// glob whose folder prefix is outside.
#[test]
fn a_root_or_a_glob_outside_every_worktree_is_refused() {
    let fixture = Fixture::beside();
    let outside = tempfile::TempDir::new().unwrap();
    let named = outside.path().to_string_lossy().into_owned();

    for scope in [Scope::Working, Scope::Sha("HEAD".to_string())] {
        assert_refused(
            locate_review(fixture.main.path(), Some(&named), scope),
            &named,
        );
    }

    let pattern = format!("{named}/*.rs");
    assert_refused(
        locate_review(fixture.main.path(), None, Scope::Glob(pattern.clone())),
        &pattern,
    );
}

/// A link inside a worktree whose target folder is outside the repository is
/// judged by where it leads, and refused.
#[cfg(unix)]
#[test]
fn a_linked_folder_leading_outside_the_repository_is_refused() {
    let fixture = Fixture::beside();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret.rs"), "TOP SECRET").unwrap();
    std::os::unix::fs::symlink(outside.path(), fixture.lane.root.join("link")).unwrap();
    let named = format!("{}/link/secret.rs", fixture.lane_root());

    let result = locate_review(fixture.main.path(), None, Scope::File(named.clone()));

    assert_refused(result, &named);
}
