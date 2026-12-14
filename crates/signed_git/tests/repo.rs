use std::path::{Path, PathBuf};
use std::process::Command;

use nostr::prelude::*;
use signed_core::{Announcement, RepoAddr};
use signed_git::{
    DiffStatus, GitCache, GitHttpAuth, LocalRepo, Nip34Binding, Nip34Kind, Nip34Metadata,
    NostrOwner, PatchParser, RefRejection, Repo, WorktreeSnapshot,
};

#[test]
fn blocks_parent_components() {
    assert_eq!(GitCache::sanitize_path_component(".."), "_");
    assert_eq!(GitCache::sanitize_path_component("."), "_");
    assert_eq!(GitCache::sanitize_path_component("../.."), ".._..");
    assert_eq!(GitCache::sanitize_path_component("a/../b"), "a_.._b");
}

#[test]
fn concurrent_ensure_clone_succeeds_for_every_caller() {
    let server = tempfile::tempdir().expect("tempdir");
    let server_repo = bare_server(server.path(), "npub1test", "repo");

    let (work_dir, work_repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&work_repo, "initial");
    let work_dir = work_dir.path();

    let base_url = format!("file://{}", server.path().display());
    Repo::open(work_dir)
        .expect("open")
        .push_all(&base_url, "npub1test", "repo", false, None)
        .expect("push");

    let cache_dir = tempfile::tempdir().expect("tempdir");
    let cache = GitCache::new(cache_dir.path().to_path_buf());
    let addr = RepoAddr::new(Keys::generate().public_key(), "repo");
    let clone_url = format!("file://{}", server_repo.display());

    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                cache
                    .ensure_clone(&addr, &[&clone_url], None)
                    .expect("ensure_clone");
            });
        }
    });

    assert!(cache.open(&addr).expect("open").is_some());
}

#[test]
fn ensure_clone_recovers_from_a_leftover_directory() {
    let server = tempfile::tempdir().expect("tempdir");
    let server_repo = bare_server(server.path(), "npub1test", "repo");

    let (work_dir, work_repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&work_repo, "initial");
    let work_dir = work_dir.path();

    let base_url = format!("file://{}", server.path().display());
    Repo::open(work_dir)
        .expect("open")
        .push_all(&base_url, "npub1test", "repo", false, None)
        .expect("push");

    let cache_dir = tempfile::tempdir().expect("tempdir");
    let cache = GitCache::new(cache_dir.path().to_path_buf());
    let addr = RepoAddr::new(Keys::generate().public_key(), "repo");
    let clone_url = format!("file://{}", server_repo.display());

    // Simulate the remains of an interrupted clone.
    let leftover = cache.repo_path(&addr);
    std::fs::create_dir_all(&leftover).expect("mkdir");

    cache
        .ensure_clone(&addr, &[&clone_url], None)
        .expect("ensure_clone");

    assert!(cache.open(&addr).expect("open").is_some());
}

#[test]
fn root_commit_reports_the_first_ancestor() {
    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");

    let dir = dir.path();
    let root = repo.root_commit().expect("root").expect("commit");
    assert_eq!(root.len(), 40);

    std::fs::write(dir.join("b.txt"), b"two").expect("write");
    commit_all(&repo, "second");
    assert_eq!(
        repo.root_commit().expect("root").as_deref(),
        Some(root.as_str())
    );
}

#[test]
fn push_all_mirrors_branches_and_tags() {
    let server = tempfile::tempdir().unwrap();
    let server_repo = bare_server(server.path(), "npub1test", "my-repo");

    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let dir = dir.path();

    git_run(dir, &["checkout", "-b", "feature"]);
    std::fs::write(dir.join("b.txt"), b"two").expect("write");
    commit_all(&repo, "feature work");
    git_run(dir, &["checkout", "-"]);
    git_run(dir, &["tag", "v1.0"]);

    let base_url = format!("file://{}", server.path().display());
    Repo::open(dir)
        .expect("open")
        .push_all(&base_url, "npub1test", "my-repo", false, None)
        .expect("push");

    let refs = git_in(&server_repo, &["show-ref"]).expect("server refs");
    assert!(refs.contains("refs/heads/main"));
    assert!(refs.contains("refs/heads/feature"));
    assert!(refs.contains("refs/tags/v1.0"));
}

#[test]
fn ls_remote_lists_branches_and_tags_only() {
    let server = tempfile::tempdir().unwrap();
    let server_repo = bare_server(server.path(), "npub1test", "my-repo");

    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let dir = dir.path();

    git_run(dir, &["branch", "feature"]);
    git_run(dir, &["tag", "v1"]);
    git_run(dir, &["tag", "-a", "v2", "-m", "annotated"]);

    let base_url = format!("file://{}", server.path().display());
    let local = Repo::open(dir).expect("open");
    local
        .push_all(&base_url, "npub1test", "my-repo", false, None)
        .expect("push");

    // Refs outside heads and tags, and the HEAD symref line, are not listed.
    let main = git_in(dir, &["rev-parse", "refs/heads/main"]).expect("main oid");
    git_run(&server_repo, &["update-ref", "refs/nostr/abc", &main]);

    let remote = local
        .ls_remote(&format!("file://{}", server_repo.display()), None)
        .expect("ls-remote");
    let names: Vec<String> = remote.iter().map(|(name, _)| name.clone()).collect();

    assert_eq!(
        names,
        vec![
            "refs/heads/feature".to_owned(),
            "refs/heads/main".to_owned(),
            "refs/tags/v1".to_owned(),
            "refs/tags/v2".to_owned(),
        ]
    );
    assert_eq!(
        remote
            .iter()
            .find(|(name, _)| name == "refs/heads/main")
            .map(|(_, oid)| oid.as_str()),
        Some(main.as_str())
    );
    // The annotated tag lists the tag object, matching the local ref state,
    // without a peeled `^{}` duplicate.
    let v2 = git_in(dir, &["rev-parse", "refs/tags/v2"]).expect("v2 oid");
    assert_eq!(
        remote
            .iter()
            .find(|(name, _)| name == "refs/tags/v2")
            .map(|(_, oid)| oid.as_str()),
        Some(v2.as_str())
    );
}

#[test]
fn remote_head_reads_the_default_branch() {
    let server = tempfile::tempdir().expect("server");
    let server_repo = bare_server(server.path(), "npub1test", "my-repo");

    let (_dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");

    let base_url = format!("file://{}", server.path().display());
    repo.push_main(&base_url, "npub1test", "my-repo", None)
        .expect("push");
    git_run(&server_repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    let url = format!("file://{}", server_repo.display());
    assert_eq!(
        repo.remote_head(&url, None).expect("remote head"),
        Some("main".to_owned())
    );
}

#[test]
fn push_all_force_updates_diverged_remote_branches() {
    let server = tempfile::tempdir().unwrap();
    let server_repo = bare_server(server.path(), "npub1test", "my-repo");

    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    std::fs::write(dir.path().join("b.txt"), b"two").expect("write");
    commit_all(&repo, "second");
    let dir = dir.path();

    let base_url = format!("file://{}", server.path().display());
    let local = Repo::open(dir).expect("open");
    local
        .push_all(&base_url, "npub1test", "my-repo", false, None)
        .expect("initial push");
    let before = git_in(&server_repo, &["rev-parse", "refs/heads/main"]).expect("server main");

    // Diverge local main from the pushed state.
    git_run(dir, &["reset", "-q", "--hard", "HEAD~1"]);
    std::fs::write(dir.join("c.txt"), b"three").expect("write");
    commit_all(&repo, "diverged");

    assert!(
        local
            .push_all(&base_url, "npub1test", "my-repo", false, None)
            .is_err()
    );
    assert_eq!(
        git_in(&server_repo, &["rev-parse", "refs/heads/main"]).expect("server main unchanged"),
        before
    );

    local
        .push_all(&base_url, "npub1test", "my-repo", true, None)
        .expect("force push");

    assert_eq!(
        git_in(dir, &["rev-parse", "refs/heads/main"]).expect("local main"),
        git_in(&server_repo, &["rev-parse", "refs/heads/main"]).expect("server main")
    );
}

#[test]
fn push_refspecs_deletes_server_refs_missing_locally() {
    let server = tempfile::tempdir().unwrap();
    let server_repo = bare_server(server.path(), "npub1test", "my-repo");

    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let dir = dir.path();

    git_run(dir, &["branch", "feature"]);
    git_run(dir, &["tag", "v1"]);

    let base_url = format!("file://{}", server.path().display());
    let local = Repo::open(dir).expect("open");
    local
        .push_all(&base_url, "npub1test", "my-repo", false, None)
        .expect("initial push");

    git_run(dir, &["branch", "-D", "feature"]);
    git_run(dir, &["tag", "-d", "v1"]);

    local
        .push_refspecs(
            &base_url,
            "npub1test",
            "my-repo",
            &[
                "+refs/heads/*:refs/heads/*",
                "+refs/tags/*:refs/tags/*",
                ":refs/heads/feature",
                ":refs/tags/v1",
            ],
            None,
        )
        .expect("push with deletions");

    let refs = git_in(&server_repo, &["show-ref"]).expect("server refs");
    assert!(refs.contains("refs/heads/main"));
    assert!(!refs.contains("refs/heads/feature"));
    assert!(!refs.contains("refs/tags/v1"));
}

#[test]
fn fetch_refs_brings_server_only_branches_into_local() {
    let server = tempfile::tempdir().unwrap();
    bare_server(server.path(), "npub1test", "my-repo");

    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let dir = dir.path();
    git_run(dir, &["branch", "feature"]);

    let base_url = format!("file://{}", server.path().display());
    Repo::open(dir)
        .expect("open")
        .push_all(&base_url, "npub1test", "my-repo", false, None)
        .expect("push");
    let feature = git_in(dir, &["rev-parse", "refs/heads/feature"]).expect("feature oid");

    // A repository that never had the branch fetches it by name.
    let (other_dir, _other_repo) = fixture(&[("unrelated.txt", b"x")]);
    let other = Repo::open(other_dir.path()).expect("open other");
    let server_url = format!("file://{}/npub1test/my-repo.git", server.path().display());
    other
        .fetch_refs(
            &[&server_url],
            "+refs/heads/feature:refs/heads/feature",
            None,
        )
        .expect("fetch ref");

    assert_eq!(
        git_in(other_dir.path(), &["rev-parse", "refs/heads/feature"]).expect("fetched feature"),
        feature
    );
}

#[test]
fn ref_state_matches_the_git_cli_ref_listing() {
    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let dir = dir.path();

    git_run(dir, &["branch", "browse-group"]);
    git_run(dir, &["checkout", "-q", "-b", "new-search"]);
    std::fs::write(dir.join("b.txt"), b"two").expect("write");
    commit_all(&repo, "search work");
    git_run(dir, &["checkout", "-q", "-"]);
    git_run(dir, &["tag", "v1"]);

    let listing = |repo: &Repo| {
        let mut refs = repo.ref_state().expect("ref state").refs;
        refs.sort();
        refs
    };

    // Loose refs.
    let loose = listing(&Repo::open(dir).expect("open"));

    // Packed refs.
    git_run(dir, &["pack-refs", "--all"]);
    let packed = listing(&Repo::open(dir).expect("open"));

    let output = git_run(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
            "refs/tags",
        ],
    );
    let mut cli = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| {
            let (name, oid) = line.split_once(' ').expect("for-each-ref format");
            (name.to_owned(), oid.to_owned())
        })
        .collect::<Vec<_>>();
    cli.sort();

    assert_eq!(loose, cli);
    assert_eq!(packed, cli);
    assert!(
        loose
            .iter()
            .any(|(name, _)| name == "refs/heads/new-search")
    );
    assert!(
        loose
            .iter()
            .any(|(name, _)| name == "refs/heads/browse-group")
    );
}

#[test]
fn repo_ref_state_lists_branches_tags_and_head() {
    let (_dir, repo) = fixture(&[("a.txt", b"hello")]);
    commit_all(&repo, "initial");
    let workdir = repo.workdir().expect("workdir").to_path_buf();

    let state = repo.ref_state().expect("refs");

    let branch = repo.current_branch().expect("on a branch");
    assert_eq!(state.head.as_deref(), Some(branch.as_str()));
    assert_eq!(state.refs.len(), 1);
    assert_eq!(state.refs[0].0, format!("refs/heads/{branch}"));
    assert_eq!(state.refs[0].1.len(), 40);

    git_run(&workdir, &["branch", "feature"]);
    git_run(&workdir, &["tag", "v1.0"]);

    let state = repo.ref_state().expect("refs");
    let mut expected: Vec<String> = vec![
        format!("refs/heads/{branch}"),
        "refs/heads/feature".to_owned(),
        "refs/tags/v1.0".to_owned(),
    ];
    expected.sort();
    assert_eq!(
        state
            .refs
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>(),
        expected
    );

    git_run(&workdir, &["checkout", "--detach"]);
    let state = repo.ref_state().expect("refs");
    assert!(state.head.is_none());
    assert_eq!(state.refs.len(), 3);
}

/// Creates a repository fixture with the given files.
fn fixture(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Repo) {
    let dir = tempfile::tempdir().expect("tempdir");
    gix::init(&dir).expect("init");

    for (rel, bytes) in files {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, bytes).expect("write");
    }

    let repo = Repo::open(dir.path()).expect("open");
    (dir, repo)
}

/// Stages and commits every change in the repository.
fn commit_all(repo: &Repo, message: &str) {
    git_run(repo.workdir().expect("workdir"), &["add", "-A"]);
    git_run(repo.workdir().expect("workdir"), &["commit", "-m", message]);
}

#[test]
fn merge_base_finds_the_fork_point_and_reports_unrelated_history() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    let initial = Repo::init(&path, "My Repo", "desc").expect("init");
    let repo = Repo::open(&path).expect("open");

    git_run(&path, &["checkout", "-b", "feature"]);
    std::fs::write(path.join("feature.txt"), "feature\n").expect("write");
    commit_all(&repo, "feature commit");
    git_run(&path, &["checkout", "main"]);
    std::fs::write(path.join("main.txt"), "main\n").expect("write");
    commit_all(&repo, "mainline commit");

    assert_eq!(
        repo.merge_base("feature", "main")
            .expect("merge base")
            .as_deref(),
        Some(initial.as_str())
    );

    git_run(&path, &["checkout", "--orphan", "orphan"]);
    std::fs::write(path.join("orphan.txt"), "orphan\n").expect("write");
    commit_all(&repo, "orphan commit");
    assert_eq!(repo.merge_base("orphan", "main").expect("ok"), None);

    assert!(repo.merge_base("orphan", "no-such-ref").is_err());
}

#[test]
fn sync_status_lists_commits_missing_from_nostr() {
    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let root = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("root");

    std::fs::write(dir.path().join("b.txt"), b"two").expect("write");
    commit_all(&repo, "second");
    let second = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("second");

    std::fs::write(dir.path().join("c.txt"), b"three").expect("write");
    commit_all(&repo, "third");
    let third = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("third");

    let branch = repo.current_branch().expect("branch");
    let ahead = repo.sync_status(&[(format!("refs/heads/{branch}"), root.clone())]);
    assert_eq!(ahead.head.as_deref(), Some(branch.as_str()));
    assert_eq!(ahead.ahead_commits.len(), 2);
    assert!(ahead.ahead_commits.contains(&second));
    assert!(ahead.ahead_commits.contains(&third));
    assert!(!ahead.ahead_commits.contains(&root));

    let in_sync = repo.sync_status(&[(format!("refs/heads/{branch}"), third)]);
    assert!(in_sync.ahead_commits.is_empty());

    let missing = repo.sync_status(&[(format!("refs/heads/{branch}"), "0".repeat(40))]);
    assert!(missing.ahead_commits.is_empty());
}

#[test]
fn clone_fetches_the_nostr_refs_in_one_pass() {
    let server = tempfile::tempdir().expect("tempdir");
    let server_repo = bare_server(server.path(), "npub1test", "repo");
    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let head = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("head");
    let base_url = format!("file://{}", server.path().display());
    repo.push_all(&base_url, "npub1test", "repo", false, None)
        .expect("push");
    git_run(&server_repo, &["update-ref", "refs/nostr/abc", &head]);

    let clone_dir = tempfile::tempdir().expect("tempdir");
    let clone = clone_dir.path().join("clone");
    let url = format!("file://{}", server_repo.display());
    Repo::clone(&[&url], &clone, None).expect("clone");

    assert_eq!(
        git_in(&clone, &["rev-parse", "refs/nostr/abc"]).expect("nostr ref"),
        head
    );
}

#[test]
fn publishing_a_commit_advances_the_remote_tip() {
    let server = tempfile::tempdir().expect("tempdir");
    let server_repo = bare_server(server.path(), "npub1test", "my-repo");

    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let root = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("root");

    std::fs::write(dir.path().join("b.txt"), b"two").expect("write");
    commit_all(&repo, "second");
    let second = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("second");

    std::fs::write(dir.path().join("c.txt"), b"three").expect("write");
    commit_all(&repo, "third");
    let third = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("third");

    let branch = repo.current_branch().expect("branch");
    let refname = format!("refs/heads/{branch}");
    let base_url = format!("file://{}", server.path().display());

    let root_refspec = format!("+{root}:{refname}");
    repo.push_refspecs(
        &base_url,
        "npub1test",
        "my-repo",
        &[root_refspec.as_str()],
        None,
    )
    .expect("publish root");
    assert_eq!(
        git_in(&server_repo, &["rev-parse", refname.as_str()]).expect("server tip"),
        root
    );

    let status = repo.sync_status(&[(refname.clone(), root.clone())]);
    assert_eq!(status.ahead_commits.len(), 2);
    assert!(status.ahead_commits.contains(&second));
    assert!(status.ahead_commits.contains(&third));

    let second_refspec = format!("+{second}:{refname}");
    repo.push_refspecs(
        &base_url,
        "npub1test",
        "my-repo",
        &[second_refspec.as_str()],
        None,
    )
    .expect("publish second");
    assert_eq!(
        git_in(&server_repo, &["rev-parse", refname.as_str()]).expect("server tip"),
        second
    );

    let status = repo.sync_status(&[(refname, second.clone())]);
    assert_eq!(status.ahead_commits, vec![third]);
}

#[test]
fn sync_status_skips_a_merged_commit_that_would_rewind_the_branch() {
    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let root = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("root");
    let branch = repo.current_branch().expect("branch");
    let refname = format!("refs/heads/{branch}");

    git_run(dir.path(), &["checkout", "-q", "-b", "side"]);
    std::fs::write(dir.path().join("side.txt"), b"side").expect("write");
    commit_all(&repo, "side work");
    let side = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("side");

    git_run(dir.path(), &["checkout", "-q", branch.as_str()]);
    std::fs::write(dir.path().join("main.txt"), b"main").expect("write");
    commit_all(&repo, "main work");
    let mainline = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("mainline");
    assert_ne!(root, mainline);

    git_run(
        dir.path(),
        &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
    );
    let merge = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("merge");

    let status = repo.sync_status(&[(refname, mainline)]);
    assert!(status.ahead_commits.contains(&merge));
    assert!(!status.ahead_commits.contains(&root));
    // Publishing the side commit would drop the merge and everything after it.
    assert!(!status.ahead_commits.contains(&side));
}

#[test]
fn sync_status_skips_a_diverged_history() {
    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let root = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("root");
    let branch = repo.current_branch().expect("branch");
    let refname = format!("refs/heads/{branch}");

    std::fs::write(dir.path().join("published.txt"), b"published").expect("write");
    commit_all(&repo, "published");
    let published = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("published");

    git_run(dir.path(), &["reset", "-q", "--hard", root.as_str()]);
    std::fs::write(dir.path().join("local.txt"), b"local").expect("write");
    commit_all(&repo, "local");
    let local = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("local");

    let status = repo.sync_status(&[(refname, published)]);
    assert!(status.ahead_commits.is_empty());
    assert!(!status.ahead_commits.contains(&local));
    assert_eq!(status.diverged_head.as_deref(), Some(local.as_str()));
}

#[test]
fn sync_status_clears_diverged_head_when_behind_or_missing_remote_commit() {
    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let root = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("root");
    let branch = repo.current_branch().expect("branch");
    let refname = format!("refs/heads/{branch}");

    std::fs::write(dir.path().join("published.txt"), b"published").expect("write");
    commit_all(&repo, "published");
    let published = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("published");

    // Rewind local HEAD so it is strictly behind the published commit.
    git_run(dir.path(), &["reset", "-q", "--hard", root.as_str()]);
    let behind = repo.sync_status(&[(refname.clone(), published)]);
    assert!(behind.ahead_commits.is_empty());
    assert_eq!(behind.diverged_head, None);

    // Remote commit absent from the local object database.
    let missing = repo.sync_status(&[(refname, "0".repeat(40))]);
    assert!(missing.ahead_commits.is_empty());
    assert_eq!(missing.diverged_head, None);
}

#[test]
fn check_fast_forward_validates_branches_tags_and_other_refs() {
    let (dir, repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&repo, "initial");
    let root = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("root");

    std::fs::write(dir.path().join("b.txt"), b"two").expect("write");
    commit_all(&repo, "second");
    let second = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("second");

    git_run(dir.path(), &["reset", "-q", "--hard", root.as_str()]);
    std::fs::write(dir.path().join("c.txt"), b"three").expect("write");
    commit_all(&repo, "diverged");
    let diverged = git_in(dir.path(), &["rev-parse", "HEAD"]).expect("diverged");
    let missing = "0".repeat(40);

    // Equal OID and fast-forward branch update are allowed.
    assert_eq!(
        repo.check_fast_forward("refs/heads/main", &root, &root)
            .expect("equal"),
        None
    );
    assert_eq!(
        repo.check_fast_forward("refs/heads/main", &root, &second)
            .expect("ff"),
        None
    );

    // Diverged, strictly behind, and missing remote OID are rejected.
    assert_eq!(
        repo.check_fast_forward("refs/heads/main", &second, &diverged)
            .expect("diverged"),
        Some(RefRejection::NonFastForward {
            name: "refs/heads/main".to_owned(),
            remote: second.clone(),
        })
    );
    assert_eq!(
        repo.check_fast_forward("refs/heads/main", &second, &root)
            .expect("behind"),
        Some(RefRejection::NonFastForward {
            name: "refs/heads/main".to_owned(),
            remote: second.clone(),
        })
    );
    assert_eq!(
        repo.check_fast_forward("refs/heads/main", &missing, &diverged)
            .expect("missing remote"),
        Some(RefRejection::NonFastForward {
            name: "refs/heads/main".to_owned(),
            remote: missing.clone(),
        })
    );

    // Existing tag with a different target is rejected; identical target is allowed.
    assert_eq!(
        repo.check_fast_forward("refs/tags/v1", &root, &second)
            .expect("tag conflict"),
        Some(RefRejection::TagExists {
            name: "refs/tags/v1".to_owned(),
            remote: root.clone(),
        })
    );
    assert_eq!(
        repo.check_fast_forward("refs/tags/v1", &root, &root)
            .expect("same tag"),
        None
    );

    // Other refs (such as refs/nostr/*) are not subject to fast-forward rejection.
    assert_eq!(
        repo.check_fast_forward("refs/nostr/abc", &second, &diverged)
            .expect("nostr ref"),
        None
    );
}

#[test]
fn split_patch_series_splits_real_multi_commit_mboxes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    let initial = Repo::init(&path, "My Repo", "desc").expect("init");
    let repo = Repo::open(&path).expect("open");

    git_run(&path, &["checkout", "-b", "feature"]);
    std::fs::write(path.join("one.txt"), "one\n").expect("write");
    commit_all(&repo, "first commit");
    std::fs::write(path.join("two.txt"), "two\n").expect("write");
    commit_all(&repo, "second commit");

    let series = repo
        .format_patch_between(&initial, "feature")
        .expect("series");
    let parts = PatchParser::split_patch_series(&series);

    assert_eq!(parts.len(), 2);
    assert!(parts[0].contains("Subject: [PATCH 1/2] first commit"));
    assert!(parts[1].contains("Subject: [PATCH 2/2] second commit"));
    let first = parts[0].lines().next().expect("first header");
    let second = parts[1].lines().next().expect("second header");
    assert!(first.starts_with("From ") && first.len() >= 45);
    assert_ne!(first, second);
}

#[test]
fn head_commit_and_commits_since_track_applied_commits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    let initial = Repo::init(&path, "My Repo", "desc").expect("init");
    let repo = Repo::open(&path).expect("open");

    assert_eq!(repo.head().as_deref(), Some(initial.as_str()));
    assert_eq!(
        repo.commits_since(None).expect("commits"),
        vec![initial.clone()]
    );

    std::fs::write(path.join("one.txt"), "one\n").expect("write");
    commit_all(&repo, "first commit");
    let first = repo.head().expect("on a branch");

    std::fs::write(path.join("two.txt"), "two\n").expect("write");
    commit_all(&repo, "second commit");
    let second = repo.head().expect("on a branch");

    assert_eq!(
        repo.commits_since(Some(&initial)).expect("commits"),
        vec![first.clone(), second.clone()]
    );
    assert_eq!(
        repo.commits_since(Some(&first)).expect("commits"),
        vec![second]
    );
}

#[test]
fn working_copy_cloned_from_the_mirror_matches_head_and_origin() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mirror = dir.path().join("mirror");
    let commit = Repo::init(&mirror, "My Repo", "Does things.").expect("init");
    Repo::open(&mirror)
        .expect("open")
        .ensure_origin("https://gitnostr.com/npub1test/my-repo.git")
        .expect("origin");

    let destination = dir.path().join("folder").join("My_Repo");
    std::fs::create_dir_all(destination.parent().unwrap()).expect("parent");
    Repo::clone(
        &[format!("file://{}", mirror.display())],
        &destination,
        None,
    )
    .expect("clone");
    Repo::open(&destination)
        .expect("open")
        .set_origin("https://gitnostr.com/npub1test/my-repo.git")
        .expect("set origin");
    let working = Repo::open(&destination).expect("open");

    assert_eq!(
        working.origin_url().expect("url").as_deref(),
        Some("https://gitnostr.com/npub1test/my-repo.git")
    );
    assert_eq!(working.head().as_deref(), Some(commit.as_str()));
    assert!(destination.join("README.md").is_file());
}

#[test]
fn fast_forward_branches_moves_the_mirror_and_keeps_local_work() {
    let dir = tempfile::tempdir().expect("tempdir");
    bare_server(dir.path(), "npub1test", "repo");

    let (work_dir, work_repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&work_repo, "initial");
    let work = work_dir.path();
    let base_url = format!("file://{}", dir.path().display());
    work_repo
        .push_all(&base_url, "npub1test", "repo", false, None)
        .expect("push");

    let mirror = dir.path().join("mirror");
    git_run(
        dir.path(),
        &[
            "clone",
            "-q",
            &format!("{base_url}/npub1test/repo.git"),
            mirror.to_str().unwrap(),
        ],
    );
    let initial = git_in(&mirror, &["rev-parse", "HEAD"]).expect("initial");
    let repo = Repo::open(&mirror).expect("open");

    std::fs::write(work.join("new.txt"), b"new\n").expect("write");
    commit_all(&work_repo, "new commit");
    work_repo
        .push_all(&base_url, "npub1test", "repo", false, None)
        .expect("push");
    git_run(&mirror, &["fetch", "origin"]);
    let remote = git_in(&mirror, &["rev-parse", "refs/remotes/origin/main"]).expect("remote");
    assert_eq!(
        git_in(&mirror, &["rev-parse", "HEAD"]).expect("local"),
        initial
    );
    assert_ne!(remote, initial);

    assert!(repo.fast_forward_branches().expect("ff"));
    assert_eq!(
        git_in(&mirror, &["rev-parse", "HEAD"]).expect("local"),
        remote
    );
    assert!(mirror.join("new.txt").is_file());
    assert!(!repo.fast_forward_branches().expect("idle"));

    git_run(&mirror, &["checkout", "-b", "wip"]);
    std::fs::write(mirror.join("wip.txt"), b"wip\n").expect("write");
    commit_all(&repo, "local wip");
    let wip = git_in(&mirror, &["rev-parse", "HEAD"]).expect("wip");
    assert!(!repo.fast_forward_branches().expect("wip skipped"));
    assert_eq!(
        git_in(&mirror, &["rev-parse", "HEAD"]).expect("wip kept"),
        wip
    );
}

#[test]
fn fetch_repo_refs_imports_heads_under_a_prefix() {
    let dir = tempfile::tempdir().expect("tempdir");

    let base_server = bare_server(dir.path(), "npub1base", "base");

    let (upstream_dir, upstream_repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&upstream_repo, "initial");
    let upstream_path = upstream_dir.path();
    let initial = git_in(upstream_path, &["rev-parse", "HEAD"]).expect("initial");
    upstream_repo
        .push_all(
            &format!("file://{}", dir.path().display()),
            "npub1base",
            "base",
            false,
            None,
        )
        .expect("push");

    let base_url = format!("file://{}", base_server.display());
    let mirror = dir.path().join("mirror");
    git_run(
        dir.path(),
        &["clone", "-q", &base_url, mirror.to_str().unwrap()],
    );
    let mirror_repo = Repo::open(&mirror).expect("open");

    let fork_work = dir.path().join("fork-work");
    git_run(
        dir.path(),
        &["clone", "-q", &base_url, fork_work.to_str().unwrap()],
    );
    git_run(&fork_work, &["checkout", "-b", "feature"]);
    std::fs::write(fork_work.join("feature.txt"), "feature\n").expect("write");
    commit_all(&Repo::open(&fork_work).expect("open"), "feature commit");
    let tip = git_in(&fork_work, &["rev-parse", "HEAD"]).expect("tip");

    let fork_server = bare_server(dir.path(), "npub1fork", "fork");
    Repo::open(&fork_work)
        .expect("open")
        .push_ref(
            &format!("file://{}", fork_server.display()),
            &tip,
            "refs/heads/feature",
            None,
        )
        .expect("push");

    let dead = format!("file://{}/missing.git", dir.path().display());
    mirror_repo
        .fetch_refs(
            &[dead, format!("file://{}", fork_server.display())],
            "+refs/heads/*:refs/fork/npub1fork/fork/*",
            None,
        )
        .expect("fetch");

    assert_eq!(
        mirror_repo
            .refs_with_prefix("refs/fork/npub1fork/fork")
            .expect("refs"),
        vec!["refs/fork/npub1fork/fork/feature"]
    );
    assert_eq!(
        mirror_repo
            .refs_with_prefix("refs/heads/fork")
            .expect("refs"),
        Vec::<String>::new()
    );

    assert_eq!(
        mirror_repo
            .merge_base(
                "refs/remotes/origin/main",
                "refs/fork/npub1fork/fork/feature",
            )
            .expect("merge base")
            .as_deref(),
        Some(initial.as_str())
    );
    let patch = mirror_repo
        .format_patch_between(&initial, "refs/fork/npub1fork/fork/feature")
        .expect("patch");
    assert!(patch.contains("Subject: [PATCH] feature commit"));
    assert!(patch.contains("feature.txt"));

    mirror_repo
        .delete_refs_with_prefix("refs/fork/npub1fork/fork")
        .expect("delete");
    assert_eq!(
        mirror_repo
            .refs_with_prefix("refs/fork/npub1fork/fork")
            .expect("refs"),
        Vec::<String>::new()
    );
}

/// Runs `git` in `dir`, failing the test on a non-zero exit.
fn git_run(dir: &Path, args: &[&str]) -> std::process::Output {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test Author")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test Author")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_EDITOR", "true")
        .args(args)
        .output()
        .expect("spawn git");
    assert!(output.status.success(), "git {args:?} failed");
    output
}

fn git_in(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = git_run(dir, args);
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[test]
fn find_git_repos_reports_the_outermost_repository() {
    let root = tempfile::tempdir().expect("tempdir");
    let repo_dir = root.path().join("project").join("sub");
    std::fs::create_dir_all(&repo_dir).expect("mkdir");
    git_run(&repo_dir, &["init", "-q"]);

    let plain_dir = root.path().join("plain").join("deep");
    std::fs::create_dir_all(&plain_dir).expect("mkdir");

    let repos = LocalRepo::find_all(root.path());

    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].path, repo_dir.canonicalize().expect("canonical"));
    assert!(repos[0].nip34.is_none());
}

#[test]
fn find_git_repos_skips_repositories_nested_in_repositories() {
    let root = tempfile::tempdir().expect("tempdir");
    let outer = root.path().join("outer");
    std::fs::create_dir_all(&outer).expect("mkdir");
    git_run(&outer, &["init", "-q"]);

    let nested = outer.join("nested");
    std::fs::create_dir_all(&nested).expect("mkdir");
    git_run(&nested, &["init", "-q"]);

    let repos = LocalRepo::find_all(root.path());

    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].path, outer.canonicalize().expect("canonical"));
}

#[test]
fn find_git_repos_ignores_a_repository_above_the_scan_root() {
    let outer = tempfile::tempdir().expect("tempdir");
    git_run(outer.path(), &["init", "-q"]);

    let root = outer.path().join("scan");
    std::fs::create_dir_all(&root).expect("mkdir");

    assert!(LocalRepo::find_all(&root).is_empty());
}

/// Creates an empty bare server repository for push tests.
fn bare_server(base: &Path, owner: &str, name: &str) -> PathBuf {
    let repo = base.join(owner).join(format!("{name}.git"));
    std::fs::create_dir_all(repo.parent().expect("parent")).expect("mkdir");
    git_run(
        base,
        &["init", "--bare", "-q", repo.to_str().expect("utf8 path")],
    );
    repo
}

#[test]
fn patch_commits_lists_every_patch_in_order() {
    let patch = r#"From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001
From: Alice <alice@example.com>
Date: Tue, 1 Aug 2023 10:00:00 +0200
Subject: [PATCH 1/2] first

body one
---
 a.txt | 1 +
 1 file changed, 1 insertion(+)

diff --git a/a.txt b/a.txt
@@ -1 +1,2 @@
 a
+b

From 2222222222222222222222222222222222222222 Mon Sep 17 00:00:00 2001
From: Bob <bob@example.com>
Date: Wed, 2 Aug 2023 11:30:00 +0000
Subject: [PATCH 2/2] second

body two
---
 b.txt | 1 +
 1 file changed, 1 insertion(+)

diff --git a/b.txt b/b.txt
@@ -1 +1,2 @@
 x
+y
"#;

    let commits = PatchParser::patch_commits(patch);
    assert_eq!(commits.len(), 2);

    assert_eq!(commits[0].id, "1111111111111111111111111111111111111111");
    assert_eq!(commits[0].summary, "first");
    assert_eq!(commits[0].author, "Alice");
    assert_eq!(commits[0].time, 1690876800);

    assert_eq!(commits[1].id, "2222222222222222222222222222222222222222");
    assert_eq!(commits[1].summary, "second");
    assert_eq!(commits[1].author, "Bob");
    assert_eq!(commits[1].time, 1690975800);

    let stats = PatchParser::patch_commits_with_stats(patch);
    assert_eq!(stats.len(), 2);
    assert_eq!((stats[0].1, stats[0].2), (1, 0));
    assert_eq!((stats[1].1, stats[1].2), (1, 0));
}

#[test]
fn parses_real_format_patch_output() {
    let (dir, repo) = fixture(&[
        ("src/main.rs", b"fn main() {\n    println!(\"one\");\n}\n"),
        ("my file.txt", b"hello\n"),
        ("\u{8bf4}\u{660e}.md", "# \u{8bf4}\u{660e}\n".as_bytes()),
        ("img.png", b"\x89PNG\r\n\x1a\n\x00binary"),
    ]);
    commit_all(&repo, "initial");

    std::fs::write(
        dir.path().join("src/main.rs"),
        b"fn main() {\n    println!(\"two\");\n    println!(\"three\");\n}\n",
    )
    .expect("write");
    std::fs::write(dir.path().join("my file.txt"), b"hello world\n").expect("write");
    std::fs::write(
        dir.path().join("\u{8bf4}\u{660e}.md"),
        "# \u{8bf4}\u{660e}\nupdated\n",
    )
    .expect("write");
    std::fs::remove_file(dir.path().join("img.png")).expect("remove");
    std::fs::write(dir.path().join("new file.md"), b"# new\n").expect("write");
    commit_all(&repo, "changes");

    let output = git_run(dir.path(), &["format-patch", "-1", "--stdout"]);
    let patch = String::from_utf8(output.stdout).expect("patch is utf-8");

    let diff = PatchParser::patch_diffs(&patch).expect("parse real format-patch output");

    let by_path = |path: &str| {
        diff.files
            .iter()
            .find(|file| file.path == path)
            .unwrap_or_else(|| panic!("missing file {path:?}"))
    };

    let file = by_path("my file.txt");
    assert_eq!(file.status, DiffStatus::Modified);
    assert_eq!(file.insertions, 1);

    let file = by_path("\u{8bf4}\u{660e}.md");
    assert_eq!(file.status, DiffStatus::Modified);
    assert_eq!(file.insertions, 1);

    let file = by_path("src/main.rs");
    assert_eq!(file.status, DiffStatus::Modified);
    assert_eq!(file.insertions, 2);
    assert_eq!(file.deletions, 1);
    assert!(!file.hunks.is_empty());

    let file = by_path("new file.md");
    assert_eq!(file.status, DiffStatus::Added);
    assert_eq!(file.insertions, 1);

    let file = by_path("img.png");
    assert_eq!(file.status, DiffStatus::Deleted);
    assert!(file.binary);
    assert!(file.hunks.is_empty());
    assert_eq!(file.insertions, 0);
    assert_eq!(file.deletions, 0);
}

#[test]
fn entries_at_lists_a_commits_files_directories_first() {
    let (_dir, repo) = fixture(&[
        ("README", b"plain"),
        ("docs/README.md", b"# Docs"),
        ("notes.txt", b"one"),
        ("readme.md", b"# Title"),
        ("src/lib.rs", b"fn old() {}"),
    ]);
    commit_all(&repo, "initial");
    let first = repo.head_commit().expect("head").expect("commit").id;

    let expected = vec![
        PathBuf::from("docs"),
        PathBuf::from("src"),
        PathBuf::from("README"),
        PathBuf::from("docs/README.md"),
        PathBuf::from("notes.txt"),
        PathBuf::from("readme.md"),
        PathBuf::from("src/lib.rs"),
    ];

    let entries = repo.entries_at(&first).expect("entries");
    assert_eq!(entries, expected);
    assert_eq!(repo.entries().expect("entries"), expected);
    assert_eq!(
        WorktreeSnapshot::pick_readme(&entries).as_deref(),
        Some(Path::new("readme.md"))
    );
}

#[test]
fn read_at_reads_the_files_of_that_commit() {
    let (dir, repo) = fixture(&[("notes.txt", b"one"), ("src/lib.rs", b"fn old() {}")]);
    commit_all(&repo, "initial");
    let first = repo.head_commit().expect("head").expect("commit").id;

    std::fs::write(dir.path().join("src/lib.rs"), b"fn new() {}").expect("write");
    std::fs::remove_file(dir.path().join("notes.txt")).expect("remove");
    commit_all(&repo, "second");
    let second = repo.head_commit().expect("head").expect("commit").id;

    assert_eq!(
        repo.read_at(&first, Path::new("src/lib.rs"))
            .expect("read")
            .as_deref(),
        Some(b"fn old() {}".as_slice())
    );
    assert_eq!(
        repo.read_at(&second, Path::new("src/lib.rs"))
            .expect("read")
            .as_deref(),
        Some(b"fn new() {}".as_slice())
    );
    assert_eq!(
        repo.read_at(&second, Path::new("notes.txt")).expect("read"),
        None
    );
    assert_eq!(repo.read_at(&second, Path::new("src")).expect("read"), None);
    assert!(
        repo.read_at("0000000000000000000000000000000000000000", Path::new("src"))
            .is_err()
    );
}

/// Creates a fresh repository in a temp directory.
fn init_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    std::fs::create_dir_all(&path).expect("mkdir");
    git(&path, &["init", "-q"]);
    (dir, path)
}

/// Runs `git` in `dir`, failing the test on a non-zero exit.
fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test Author")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test Author")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_EDITOR", "true")
        .args(args)
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {args:?} failed");
}

/// Generates a fresh public key.
fn key() -> PublicKey {
    Keys::generate().public_key()
}

/// Encodes a NIP-34 coordinate as an `naddr` string.
fn naddr(kind: Kind, owner: PublicKey, identifier: &str) -> String {
    let coordinate = Coordinate::new(kind, owner).identifier(identifier);
    Nip19Coordinate::new(coordinate, Vec::<RelayUrl>::new())
        .to_bech32()
        .expect("naddr")
}

/// Opens the repository at `path` and returns its NIP-34 binding.
fn binding_of(path: &Path) -> Option<Nip34Binding> {
    Repo::open(path).ok()?.nip34_binding()
}

#[test]
fn plain_repository_has_no_binding() {
    let (_dir, path) = init_repo();
    assert!(binding_of(&path).is_none());
}

#[test]
fn nip34_json_marks_a_repository_initialized() {
    let (_dir, path) = init_repo();
    let owner = key();
    let npub = owner.to_bech32().expect("npub");
    std::fs::write(
        path.join("nip34.json"),
        format!(r#"{{"identifier":"my-repo","owner":"{npub}"}}"#),
    )
    .expect("write");

    let binding = binding_of(&path).expect("binding");
    assert_eq!(binding.kind, Nip34Kind::Initialized);
    assert!(binding.signals.nip34_json);
    assert_eq!(binding.owner, Some(owner));
    assert_eq!(binding.identifier.as_deref(), Some("my-repo"));
}

#[test]
fn malformed_nip34_json_is_ignored() {
    let (_dir, path) = init_repo();
    std::fs::write(path.join("nip34.json"), b"not json").expect("write");

    assert!(binding_of(&path).is_none());
}

#[test]
fn commit_patch_applies_cleanly_to_parent() {
    let (dir, path) = init_repo();
    git(&path, &["config", "user.name", "Test Author"]);
    git(&path, &["config", "user.email", "test@example.com"]);
    std::fs::write(path.join("file.txt"), "one\n").expect("write");
    git(&path, &["add", "."]);
    git(&path, &["commit", "-q", "-m", "first"]);
    std::fs::write(path.join("file.txt"), "two\n").expect("write");
    std::fs::write(path.join("file2.txt"), "added\n").expect("write");
    git(&path, &["add", "."]);
    git(&path, &["commit", "-q", "-m", "second"]);

    let patch = Repo::open(&path)
        .expect("open repo")
        .commit_patch("HEAD")
        .expect("commit patch");
    assert!(patch.contains("diff --git a/file.txt b/file.txt"));
    assert!(patch.contains("diff --git a/file2.txt b/file2.txt"));
    assert!(patch.contains("--- /dev/null"));
    assert!(patch.contains("+added"));

    let patch_path = dir.path().join("head.patch");
    std::fs::write(&patch_path, &patch).expect("write patch");
    git(&path, &["checkout", "-q", "--detach", "HEAD~1"]);
    git(
        &path,
        &["apply", patch_path.to_str().expect("utf8 patch path")],
    );

    let applied = std::fs::read_to_string(path.join("file.txt")).expect("read");
    assert_eq!(applied, "two\n");
    assert_eq!(
        std::fs::read_to_string(path.join("file2.txt")).expect("read"),
        "added\n"
    );
}

#[test]
fn nak_exclude_and_state_refs_are_detected() {
    let (_dir, path) = init_repo();

    std::fs::create_dir_all(path.join(".git/info")).expect("mkdir");
    std::fs::write(path.join(".git/info/exclude"), "nip34.json\n").expect("write");

    git(&path, &["commit", "-q", "--allow-empty", "-m", "initial"]);
    git(
        &path,
        &["update-ref", "refs/heads/nip34/state/HEAD", "HEAD"],
    );

    let binding = binding_of(&path).expect("binding");
    assert_eq!(binding.kind, Nip34Kind::Initialized);
    assert!(binding.signals.nip34_excluded);
    assert!(binding.signals.nip34_state_refs);
}

#[test]
fn nostr_repo_config_marks_a_repository_initialized() {
    let (_dir, path) = init_repo();
    let owner = key();
    let naddr = naddr(Kind::GitRepoAnnouncement, owner, "my-repo");
    git(&path, &["config", "nostr.repo", &naddr]);

    let binding = binding_of(&path).expect("binding");
    assert_eq!(binding.kind, Nip34Kind::Initialized);
    assert!(binding.signals.nostr_repo_config);
    assert_eq!(binding.owner, Some(owner));
    assert_eq!(binding.identifier.as_deref(), Some("my-repo"));
}

#[test]
fn the_written_nostr_repo_marker_is_detected() {
    let (_dir, path) = init_repo();
    let owner = key();
    let naddr = naddr(Kind::GitRepoAnnouncement, owner, "my-repo");

    Repo::open(&path)
        .expect("open")
        .set_nostr_repo(&naddr)
        .expect("write marker");

    let binding = binding_of(&path).expect("binding");
    assert_eq!(binding.kind, Nip34Kind::Initialized);
    assert!(binding.signals.nostr_repo_config);
    assert_eq!(binding.owner, Some(owner));
    assert_eq!(binding.identifier.as_deref(), Some("my-repo"));
}

#[test]
fn written_nip34_json_matches_nak_and_stays_out_of_git() {
    let (_dir, path) = init_repo();
    let owner = key();
    let announcement = Announcement {
        event_id: EventId::from_hex(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .expect("event id"),
        id: "my-repo".to_owned(),
        owner,
        created_at: Timestamp::now(),
        name: Some("My Repo".to_owned()),
        description: None,
        web: Vec::new(),
        clone: Vec::new(),
        relays: vec![RelayUrl::parse("wss://relay.ngit.dev/").expect("relay")],
        euc: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
        maintainers: Vec::new(),
        upstream: None,
        hashtags: Vec::new(),
        private: false,
    };
    let metadata = Nip34Metadata::from_announcement(&announcement).expect("metadata");

    Repo::open(&path)
        .expect("open")
        .write_nip34_json(&metadata)
        .expect("write");

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path.join("nip34.json")).expect("read"))
            .expect("json");

    assert_eq!(
        json,
        serde_json::json!({
            "identifier": "my-repo",
            "name": "My Repo",
            "description": "",
            "owner": owner.to_bech32().expect("npub"),
            "grasp-servers": ["relay.ngit.dev"],
            "earliest-unique-commit": "0123456789abcdef0123456789abcdef01234567",
        })
    );

    let exclude = std::fs::read_to_string(path.join(".git/info/exclude")).expect("exclude");
    assert!(exclude.lines().any(|line| line == "nip34.json"));

    let status = git_in(&path, &["status", "--porcelain"]).expect("status");
    assert!(status.is_empty(), "{status}");
}

#[test]
fn nostr_remote_is_a_nip34_clone() {
    let (_dir, path) = init_repo();
    let owner = key();
    let npub = owner.to_bech32().expect("npub");
    let url = format!("nostr://{npub}/relay.ngit.dev/my-repo");
    git(&path, &["remote", "add", "origin", &url]);

    let binding = binding_of(&path).expect("binding");
    assert_eq!(binding.kind, Nip34Kind::Cloned);
    assert!(binding.signals.nostr_remote);
    assert_eq!(binding.owner, Some(owner));
    assert_eq!(binding.identifier.as_deref(), Some("my-repo"));
}

#[test]
fn nostr_urls_parse_per_nip34() {
    let owner = key();
    let npub = owner.to_bech32().expect("npub");
    let relay = |url: &str| RelayUrl::parse(url).expect("relay");

    let url = Repo::parse_nostr_url(&format!("nostr://{npub}/relay.ngit.dev/my%20repo.git"))
        .expect("url");
    assert_eq!(url.owner, NostrOwner::PublicKey(owner));
    assert_eq!(url.identifier, "my repo");
    assert_eq!(url.relays, [relay("wss://relay.ngit.dev")]);

    let url = Repo::parse_nostr_url(&format!("nostr://{npub}/my-repo")).expect("url");
    assert!(url.relays.is_empty());

    let url = Repo::parse_nostr_url("nostr://bob@example.com/ws%3A%2F%2Flocalhost%3A7334/repo")
        .expect("url");
    assert_eq!(
        url.owner,
        NostrOwner::Nip05(Nip05Address::parse("bob@example.com").expect("nip05"))
    );
    assert_eq!(url.relays, [relay("ws://localhost:7334")]);

    let url = Repo::parse_nostr_url("nostr://danconwaydev.com/ngit").expect("url");
    assert_eq!(url.identifier, "ngit");

    let relays = vec![relay("wss://relay.ngit.dev")];
    let coordinate = Coordinate::new(Kind::GitRepoAnnouncement, owner).identifier("ngit");
    let naddr = Nip19Coordinate::new(coordinate, relays.clone())
        .to_bech32()
        .expect("naddr");
    let url = Repo::parse_nostr_url(&format!("nostr://{naddr}")).expect("url");
    assert_eq!(url.owner, NostrOwner::PublicKey(owner));
    assert_eq!(url.identifier, "ngit");
    assert_eq!(url.relays, relays);

    assert_eq!(
        Repo::parse_nostr_url(&format!("https://relay.ngit.dev/{npub}/my-repo.git")),
        None
    );
    assert_eq!(
        Repo::parse_nostr_url("nostr://bad..host/relay.ngit.dev/my-repo"),
        None
    );
}

#[test]
fn nak_grasp_remote_marks_a_repository_initialized() {
    let (_dir, path) = init_repo();
    let owner = key();
    let npub = owner.to_bech32().expect("npub");
    let url = format!("https://gitnostr.com/{npub}/my-repo.git");
    git(
        &path,
        &["config", "remote.nip34/grasp/gitnostr.com.url", &url],
    );

    let binding = binding_of(&path).expect("binding");
    assert_eq!(binding.kind, Nip34Kind::Initialized);
    assert!(binding.signals.nip34_grasp_remote);
    assert!(binding.signals.grasp_remote);
    assert_eq!(binding.grasp_urls, vec![url]);
    assert_eq!(binding.owner, Some(owner));
    assert_eq!(binding.identifier.as_deref(), Some("my-repo"));
}

#[test]
fn nostr_cache_alone_is_tooling_only() {
    let (_dir, path) = init_repo();
    std::fs::write(path.join(".git/nostr-cache.lmdb"), b"cache").expect("write");

    let binding = binding_of(&path).expect("binding");
    assert_eq!(binding.kind, Nip34Kind::ToolingOnly);
    assert!(binding.signals.nostr_cache);
}

#[test]
fn grasp_urls_are_recognised_by_shape() {
    let owner = key();
    let npub = owner.to_bech32().expect("npub");

    assert!(Repo::is_grasp_url(&format!(
        "https://gitnostr.com/{npub}/my-repo.git"
    )));
    assert!(Repo::is_grasp_url(&format!(
        "grasp://gitnostr.com/{npub}/my-repo.git"
    )));

    assert!(!Repo::is_grasp_url("https://gitnostr.com/my-repo.git"));
    assert!(!Repo::is_grasp_url(
        "https://gitnostr.com/not-a-pubkey/my-repo.git"
    ));
    assert!(!Repo::is_grasp_url(&format!(
        "ssh://gitnostr.com/{npub}/my-repo.git"
    )));
}

#[test]
fn nostr_private_config_roundtrips_true_false_and_unset() {
    let (_dir, repo) = fixture(&[("a.txt", b"one")]);
    assert!(!repo.is_nostr_private());

    repo.set_nostr_private(true).expect("set true");
    assert!(repo.is_nostr_private());

    repo.set_nostr_private(false).expect("unset");
    assert!(!repo.is_nostr_private());
}

#[test]
fn cache_evict_removes_cloned_mirror() {
    let server = tempfile::tempdir().expect("tempdir");
    let server_repo = bare_server(server.path(), "npub1test", "evict-repo");
    let (work_dir, work_repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&work_repo, "initial");

    let base_url = format!("file://{}", server.path().display());
    Repo::open(work_dir.path())
        .expect("open")
        .push_all(&base_url, "npub1test", "evict-repo", false, None)
        .expect("push");

    let cache_dir = tempfile::tempdir().expect("tempdir");
    let cache = GitCache::new(cache_dir.path().to_path_buf());
    let addr = RepoAddr::new(Keys::generate().public_key(), "evict-repo");
    let clone_url = format!("file://{}", server_repo.display());

    cache
        .ensure_clone(&addr, &[&clone_url], None)
        .expect("ensure_clone");
    assert!(cache.open(&addr).expect("open").is_some());

    cache.evict(&addr);
    assert!(cache.open(&addr).expect("open after evict").is_none());
}

#[test]
fn http_auth_covers_clone_fetch_ls_remote_remote_head_and_push_refspecs() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::Stdio;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let server_dir = tempfile::tempdir().expect("server dir");
    let bare_repo = bare_server(server_dir.path(), "npub1test", "private-repo");
    git_run(&bare_repo, &["config", "http.receivepack", "true"]);

    let (work_dir, work_repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&work_repo, "initial");
    git_run(&bare_repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("local addr");
    let base_url = format!("http://{address}");
    let repo_url = format!("{base_url}/npub1test/private-repo.git");

    let keys = Keys::generate();
    let expected_header =
        futures::executor::block_on(signed_core::git_http_authorization(&repo_url, &keys))
            .expect("sign NIP-98")
            .expect("HTTP URL produces header");
    let auth = GitHttpAuth::single(&repo_url, expected_header.clone());

    let shutdown = Arc::new(AtomicBool::new(false));
    let server_root = server_dir.path().to_path_buf();
    let expected_for_server = expected_header;
    let canonical_repo_url = Url::parse(&repo_url).expect("canonical URL");
    let expected_pubkey = keys.public_key();
    let shutdown_for_server = Arc::clone(&shutdown);

    let server_handle = std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            if shutdown_for_server.load(Ordering::SeqCst) {
                break;
            }
            handle_git_http_connection(
                stream,
                &server_root,
                &expected_for_server,
                &canonical_repo_url,
                expected_pubkey,
            );
        }
    });

    fn read_chunked_body<R: BufRead>(reader: &mut R) -> Vec<u8> {
        let mut body = Vec::new();
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).unwrap_or(0) == 0 {
                break;
            }
            let size_hex = size_line.trim().split(';').next().unwrap_or("").trim();
            let chunk_size = usize::from_str_radix(size_hex, 16).unwrap_or(0);
            if chunk_size == 0 {
                let mut trailer = String::new();
                while reader.read_line(&mut trailer).unwrap_or(0) > 0 {
                    if trailer == "\r\n" || trailer == "\n" {
                        break;
                    }
                    trailer.clear();
                }
                break;
            }
            let mut chunk = vec![0u8; chunk_size];
            if reader.read_exact(&mut chunk).is_err() {
                break;
            }
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
        body
    }

    fn handle_git_http_connection(
        mut stream: TcpStream,
        root: &Path,
        expected_auth: &str,
        canonical_url: &Url,
        expected_pubkey: PublicKey,
    ) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let target = parts.next().unwrap_or("").to_owned();
        let (path_info, query_string) = target
            .split_once('?')
            .map_or((target.as_str(), ""), |(path, query)| (path, query));

        let mut authorization: Option<String> = None;
        let mut content_type: Option<String> = None;
        let mut content_length: usize = 0;
        let mut chunked = false;

        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("authorization") {
                    authorization = Some(value.to_owned());
                } else if name.eq_ignore_ascii_case("content-type") {
                    content_type = Some(value.to_owned());
                } else if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                } else if name.eq_ignore_ascii_case("transfer-encoding")
                    && value.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }

        let body = if chunked {
            read_chunked_body(&mut reader)
        } else if content_length > 0 {
            let mut buffer = vec![0u8; content_length];
            if reader.read_exact(&mut buffer).is_err() {
                return;
            }
            buffer
        } else {
            Vec::new()
        };

        let verified = authorization.as_deref().is_some_and(|header| {
            header == expected_auth
                && nostr::nips::nip98::verify_auth_header(
                    header,
                    canonical_url,
                    nostr::nips::nip98::HttpMethod::GET,
                    Timestamp::now(),
                    None,
                )
                .ok()
                    == Some(expected_pubkey)
        });

        if !verified {
            let response = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Nostr method=\"GET\"\r\nContent-Length: 12\r\nConnection: close\r\n\r\nUnauthorized";
            let _ = stream.write_all(response.as_bytes());
            return;
        }

        let mut command = Command::new("git");
        command
            .arg("http-backend")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("PATH_INFO", path_info)
            .env("QUERY_STRING", query_string)
            .env("REQUEST_METHOD", &method)
            .env("CONTENT_LENGTH", body.len().to_string())
            .env("REMOTE_USER", "nostr")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(content_type) = &content_type {
            command.env("CONTENT_TYPE", content_type);
        }

        let mut child = command.spawn().expect("spawn git http-backend");
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&body);
        }
        let output = child.wait_with_output().expect("git http-backend output");
        let raw = output.stdout;

        let (header_bytes, response_body) = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|position| (&raw[..position], &raw[position + 4..]))
            .or_else(|| {
                raw.windows(2)
                    .position(|window| window == b"\n\n")
                    .map(|position| (&raw[..position], &raw[position + 2..]))
            })
            .unwrap_or((&[][..], raw.as_slice()));

        let mut status = "200 OK".to_owned();
        let mut forwarded_headers = String::new();
        for line in String::from_utf8_lossy(header_bytes).lines() {
            if let Some(value) = line.strip_prefix("Status:") {
                status = value.trim().to_owned();
            } else if !line.trim().is_empty() {
                forwarded_headers.push_str(line.trim_end_matches('\r'));
                forwarded_headers.push_str("\r\n");
            }
        }

        let head = format!(
            "HTTP/1.1 {status}\r\n{forwarded_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            response_body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(response_body);
    }

    // Without auth, push_refspecs fails with 401.
    assert!(
        work_repo
            .push_refspecs(
                &base_url,
                "npub1test",
                "private-repo",
                &["refs/heads/main:refs/heads/main"],
                None,
            )
            .is_err()
    );

    // With NIP-98 auth, push_refspecs succeeds.
    work_repo
        .push_refspecs(
            &base_url,
            "npub1test",
            "private-repo",
            &["refs/heads/main:refs/heads/main"],
            Some(&auth),
        )
        .expect("authenticated push_refspecs");

    // ls_remote and remote_head require auth.
    assert!(work_repo.ls_remote(&repo_url, None).is_err());
    let listed = work_repo
        .ls_remote(&repo_url, Some(&auth))
        .expect("authenticated ls_remote");
    assert!(listed.iter().any(|(name, _)| name == "refs/heads/main"));

    assert!(work_repo.remote_head(&repo_url, None).is_err());
    assert_eq!(
        work_repo
            .remote_head(&repo_url, Some(&auth))
            .expect("authenticated remote_head"),
        Some("main".to_owned())
    );

    // Repo::clone requires auth.
    let clone_parent = tempfile::tempdir().expect("clone parent");
    let denied_clone = clone_parent.path().join("denied");
    assert!(Repo::clone(&[&repo_url], &denied_clone, None).is_err());

    let allowed_clone = clone_parent.path().join("allowed");
    let cloned =
        Repo::clone(&[&repo_url], &allowed_clone, Some(&auth)).expect("authenticated Repo::clone");
    assert_eq!(cloned.head(), work_repo.head());

    // Push a second commit and verify Repo::fetch requires auth and pulls the update.
    std::fs::write(work_dir.path().join("b.txt"), b"two").expect("write second file");
    commit_all(&work_repo, "second");
    let second_head = work_repo.head().expect("second head");
    work_repo
        .push_refspecs(
            &base_url,
            "npub1test",
            "private-repo",
            &["refs/heads/main:refs/heads/main"],
            Some(&auth),
        )
        .expect("authenticated second push");

    assert!(cloned.fetch(None).is_err());
    cloned.fetch(Some(&auth)).expect("authenticated fetch");
    assert_eq!(
        git_in(&allowed_clone, &["rev-parse", "refs/remotes/origin/main"]).expect("fetched tip"),
        second_head
    );

    shutdown.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(address);
    server_handle.join().expect("server thread exits cleanly");
}

fn configure_git_identity(dir: &Path) {
    git_run(dir, &["config", "user.name", "Test User"]);
    git_run(dir, &["config", "user.email", "test@example.com"]);
}

#[test]
fn apply_patch_applies_series_and_returns_created_commits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("source");
    let initial = Repo::init(&source, "My Repo", "desc").expect("init source");
    configure_git_identity(&source);

    let target = dir.path().join("target");
    git_run(
        dir.path(),
        &[
            "clone",
            "-q",
            source.to_str().expect("source utf8"),
            target.to_str().expect("target utf8"),
        ],
    );
    configure_git_identity(&target);

    let source_repo = Repo::open(&source).expect("open source");
    let target_repo = Repo::open(&target).expect("open target");

    // Single-commit mbox.
    std::fs::write(source.join("one.txt"), "one\n").expect("write one");
    commit_all(&source_repo, "first patch");
    let first_source = source_repo.head().expect("first head");
    let single_patch = source_repo
        .format_patch_between(&initial, &first_source)
        .expect("format single patch");

    let applied_single = target_repo
        .apply_patch(&single_patch)
        .expect("apply single patch");
    assert_eq!(applied_single.len(), 1);
    assert_eq!(
        applied_single,
        target_repo
            .commits_since(Some(&initial))
            .expect("commits since initial")
    );
    assert_eq!(
        std::fs::read_to_string(target.join("one.txt")).expect("read one"),
        "one\n"
    );
    assert!(target_repo.check_clean_worktree().is_ok());

    // Multi-commit mbox.
    let target_after_single = target_repo.head().expect("target head");
    std::fs::write(source.join("two.txt"), "two\n").expect("write two");
    commit_all(&source_repo, "second patch");
    std::fs::write(source.join("three.txt"), "three\n").expect("write three");
    commit_all(&source_repo, "third patch");
    let third_source = source_repo.head().expect("third head");
    let series_patch = source_repo
        .format_patch_between(&first_source, &third_source)
        .expect("format series patch");

    let applied_series = target_repo
        .apply_patch(&series_patch)
        .expect("apply series patch");
    assert_eq!(applied_series.len(), 2);
    assert_eq!(
        applied_series,
        target_repo
            .commits_since(Some(&target_after_single))
            .expect("commits since single")
    );
    assert_eq!(
        std::fs::read_to_string(target.join("two.txt")).expect("read two"),
        "two\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("three.txt")).expect("read three"),
        "three\n"
    );
    assert!(target_repo.check_clean_worktree().is_ok());
}

#[test]
fn apply_patch_aborts_cleanly_on_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("source");
    let initial = Repo::init(&source, "My Repo", "desc").expect("init source");
    configure_git_identity(&source);

    let target = dir.path().join("target");
    git_run(
        dir.path(),
        &[
            "clone",
            "-q",
            source.to_str().expect("source utf8"),
            target.to_str().expect("target utf8"),
        ],
    );
    configure_git_identity(&target);

    let source_repo = Repo::open(&source).expect("open source");
    let target_repo = Repo::open(&target).expect("open target");

    // Diverge README.md on both repos so `git am --3way` conflicts.
    std::fs::write(source.join("README.md"), "source version\n").expect("write source");
    commit_all(&source_repo, "change readme on source");
    let conflict_patch = source_repo
        .format_patch_between(&initial, "HEAD")
        .expect("format conflict patch");

    std::fs::write(target.join("README.md"), "target version\n").expect("write target");
    commit_all(&target_repo, "change readme on target");
    let target_head = target_repo.head().expect("target head");

    let error = target_repo
        .apply_patch(&conflict_patch)
        .expect_err("conflicting patch should fail");
    assert!(
        error.to_string().contains("git am failed"),
        "unexpected error: {error}"
    );
    assert_eq!(target_repo.head().as_deref(), Some(target_head.as_str()));
    assert_eq!(
        std::fs::read_to_string(target.join("README.md")).expect("read readme"),
        "target version\n"
    );
    assert!(!target.join(".git/rebase-apply").exists());
    assert!(target_repo.check_clean_worktree().is_ok());

    // Subsequent clean patch succeeds.
    git_run(&source, &["checkout", "-b", "clean", &initial]);
    std::fs::write(source.join("clean.txt"), "clean\n").expect("write clean");
    commit_all(&source_repo, "clean patch");
    let clean_patch = source_repo
        .format_patch_between(&initial, "HEAD")
        .expect("format clean patch");

    let applied = target_repo
        .apply_patch(&clean_patch)
        .expect("clean patch after conflict abort");
    assert_eq!(applied.len(), 1);
    assert_eq!(
        std::fs::read_to_string(target.join("clean.txt")).expect("read clean"),
        "clean\n"
    );
}

#[test]
fn apply_patch_rejects_empty_dirty_bare_and_in_progress() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("source");
    let initial = Repo::init(&source, "My Repo", "desc").expect("init source");
    configure_git_identity(&source);
    let source_repo = Repo::open(&source).expect("open source");

    let target = dir.path().join("target");
    git_run(
        dir.path(),
        &[
            "clone",
            "-q",
            source.to_str().expect("source utf8"),
            target.to_str().expect("target utf8"),
        ],
    );
    configure_git_identity(&target);
    let target_repo = Repo::open(&target).expect("open target");

    std::fs::write(source.join("change.txt"), "change\n").expect("write change");
    commit_all(&source_repo, "add change");
    let valid_patch = source_repo
        .format_patch_between(&initial, "HEAD")
        .expect("format patch");

    // Empty patch is rejected.
    let error = target_repo
        .apply_patch("   \n")
        .expect_err("empty patch should fail");
    assert!(error.to_string().contains("empty"));

    // Dirty tracked worktree is rejected and file stays untouched.
    let original_readme = std::fs::read_to_string(target.join("README.md")).expect("read readme");
    std::fs::write(target.join("README.md"), "dirty edits\n").expect("write dirty");
    let error = target_repo
        .apply_patch(&valid_patch)
        .expect_err("dirty checkout should fail");
    assert!(error.to_string().contains("uncommitted changes"));
    assert_eq!(
        std::fs::read_to_string(target.join("README.md")).expect("read dirty readme"),
        "dirty edits\n"
    );
    std::fs::write(target.join("README.md"), original_readme).expect("restore readme");

    // Bare repository is rejected.
    let bare = dir.path().join("bare.git");
    git_run(
        dir.path(),
        &["init", "--bare", bare.to_str().expect("bare utf8")],
    );
    let bare_repo = Repo::open(&bare).expect("open bare");
    let error = bare_repo
        .apply_patch(&valid_patch)
        .expect_err("bare repo should fail");
    assert!(error.to_string().contains("no worktree"));

    // Pre-existing in-progress git operation is rejected without aborting it.
    let rebase_apply = target.join(".git/rebase-apply");
    let marker = rebase_apply.join("applying");
    std::fs::create_dir_all(&rebase_apply).expect("create rebase-apply");
    std::fs::write(&marker, "existing\n").expect("write marker");

    let error = target_repo
        .apply_patch(&valid_patch)
        .expect_err("in-progress operation should fail");
    assert!(error.to_string().contains("already in progress"));
    assert!(marker.exists());
}

#[test]
fn commits_since_none_returns_all_commits_oldest_first() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("repo");
    let initial = Repo::init(&path, "My Repo", "desc").expect("init");
    configure_git_identity(&path);
    let repo = Repo::open(&path).expect("open");

    std::fs::write(path.join("second.txt"), "second\n").expect("write");
    commit_all(&repo, "second commit");
    let second = repo.head().expect("second head");

    assert_eq!(
        repo.commits_since(None).expect("all commits"),
        vec![initial, second]
    );
}

#[test]
fn pr_branch_name_normalizes_prefixes_punctuation_and_length() {
    assert_eq!(
        Repo::pr_branch_name("ABCDEF1234567890", Some("feat/worktree_support"), "ignored"),
        "pr/feat-worktree-support-abcdef12"
    );
    assert_eq!(
        Repo::pr_branch_name(
            "abcdef1234567890",
            Some("refs/heads/pr/pr/fix/bug"),
            "ignored"
        ),
        "pr/fix-bug-abcdef12"
    );
    assert_eq!(
        Repo::pr_branch_name("abcdef1234567890", Some("   "), "Add PR worktrees!"),
        "pr/add-pr-worktrees-abcdef12"
    );
    assert_eq!(
        Repo::pr_branch_name("abcdef1234567890", None, "!!!"),
        "pr/abcdef12"
    );

    let long_subject = format!("{}-tail", "a".repeat(47));
    let long_branch = Repo::pr_branch_name("abcdef1234567890", None, &long_subject);
    assert_eq!(long_branch, format!("pr/{}-abcdef12", "a".repeat(47)));
}

#[test]
fn worktree_pr_lifecycle_fetch_update_and_remove() {
    let temp = tempfile::tempdir().expect("tempdir");

    // Origin remote holds only the base commit; a separate GRASP-06 remote holds PR refs.
    let origin_remote = bare_server(temp.path(), "npub1origin", "repo");
    let pr_remote = bare_server(temp.path(), "npub1contrib", "repo");

    let author_dir = temp.path().join("author");
    let base_commit = Repo::init(&author_dir, "Repo", "desc").expect("init");
    configure_git_identity(&author_dir);
    let author_repo = Repo::open(&author_dir).expect("open author");

    let origin_url = format!("file://{}", origin_remote.display());
    let pr_remote_url = format!("file://{}", pr_remote.display());
    author_repo
        .push_ref(&origin_url, &base_commit, "refs/heads/main", None)
        .expect("push main to origin");

    // Clone a local checkout that only knows about origin.
    let local_dir = temp.path().join("local");
    let local_repo = Repo::clone(&[&origin_url], &local_dir, None).expect("clone local");

    // Author makes PR commit v1 and pushes it to refs/nostr/<pr_id> on the separate PR remote.
    let pr_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    std::fs::write(author_dir.join(".gitignore"), "target/\n").expect("write gitignore");
    std::fs::write(author_dir.join("feature.txt"), "v1\n").expect("write feature v1");
    commit_all(&author_repo, "pr v1");
    let pr_v1 = author_repo.head().expect("pr v1 head");
    author_repo
        .push_ref(&pr_remote_url, &pr_v1, &format!("refs/nostr/{pr_id}"), None)
        .expect("push pr v1");

    // Fetch PR commit from the separate remote (origin does not have it).
    let fetched_v1 = local_repo
        .fetch_pr_commit(
            &pr_v1,
            &[pr_id],
            &[&origin_url, &pr_remote_url],
            Some("feat/demo"),
            None,
        )
        .expect("fetch pr v1");
    assert_eq!(fetched_v1, pr_v1);

    let branch = Repo::pr_branch_name(pr_id, Some("feat/demo"), "PR v1");
    let worktree_path = temp.path().join("worktrees").join("pr-demo");
    local_repo
        .add_worktree(&branch, &worktree_path, &fetched_v1)
        .expect("add worktree");

    assert_eq!(
        std::fs::read_to_string(worktree_path.join("feature.txt")).expect("read v1"),
        "v1\n"
    );

    // Inspect worktrees and discover from a nested subdirectory of the linked worktree.
    let worktrees = local_repo.list_worktrees().expect("list worktrees");
    assert_eq!(worktrees.len(), 2);
    assert!(worktrees[0].is_main);
    assert!(!worktrees[1].is_main);

    let found = local_repo
        .worktree_for_branch(&branch)
        .expect("worktree_for_branch")
        .expect("linked worktree");
    assert_eq!(
        found.path.canonicalize().expect("canon found"),
        worktree_path.canonicalize().expect("canon target")
    );
    assert_eq!(found.head.as_deref(), Some(pr_v1.as_str()));

    let nested = worktree_path.join("subdir");
    std::fs::create_dir_all(&nested).expect("mkdir nested");
    let discovered = Repo::discover(&nested).expect("discover from linked worktree");
    assert_eq!(
        discovered
            .main_worktree_path()
            .expect("main_worktree_path")
            .expect("main path")
            .canonicalize()
            .expect("canon main"),
        local_dir.canonicalize().expect("canon local")
    );

    // Ignored build output persists across clean updates.
    let build_cache = worktree_path.join("target/cache.bin");
    std::fs::create_dir_all(build_cache.parent().expect("target parent")).expect("mkdir target");
    std::fs::write(&build_cache, b"cached").expect("write build cache");

    // Author pushes PR update v2 under a new event id.
    let update_id = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    std::fs::write(author_dir.join("feature.txt"), "v2\n").expect("write feature v2");
    commit_all(&author_repo, "pr v2");
    let pr_v2 = author_repo.head().expect("pr v2 head");
    author_repo
        .push_ref(
            &pr_remote_url,
            &pr_v2,
            &format!("refs/nostr/{update_id}"),
            None,
        )
        .expect("push pr v2");

    let fetched_v2 = local_repo
        .fetch_pr_commit(&pr_v2, &[update_id, pr_id], &[&pr_remote_url], None, None)
        .expect("fetch pr v2");
    assert_eq!(fetched_v2, pr_v2);

    // Dirty tracked file blocks update and non-force removal.
    std::fs::write(worktree_path.join("feature.txt"), "local edit\n").expect("dirty file");
    let update_err = Repo::update_worktree_branch(&worktree_path, &branch, &fetched_v2)
        .expect_err("dirty worktree must refuse update");
    assert!(update_err.to_string().contains("uncommitted changes"));

    let remove_err = local_repo
        .remove_worktree(&worktree_path, Some(&branch), false)
        .expect_err("dirty worktree must refuse non-force removal");
    assert!(
        remove_err
            .to_string()
            .contains("git worktree remove failed")
    );

    // Restore clean tracked content and update to v2; build cache remains intact.
    std::fs::write(worktree_path.join("feature.txt"), "v1\n").expect("restore v1");
    Repo::update_worktree_branch(&worktree_path, &branch, &fetched_v2).expect("update to v2");
    assert_eq!(
        std::fs::read_to_string(worktree_path.join("feature.txt")).expect("read v2"),
        "v2\n"
    );
    assert!(build_cache.is_file());

    // Main worktree removal is always refused.
    let main_err = local_repo
        .remove_worktree(&local_dir, Some("main"), true)
        .expect_err("main worktree removal must fail");
    assert!(main_err.to_string().contains("main repository worktree"));

    // Clean removal succeeds and deletes the pr/ branch.
    local_repo
        .remove_worktree(&worktree_path, Some(&branch), false)
        .expect("clean remove");
    assert!(!worktree_path.exists());
    assert!(
        local_repo
            .worktree_for_branch(&branch)
            .expect("after remove")
            .is_none()
    );
    assert!(!local_repo.branches().expect("branches").contains(&branch));

    // Force removal cleans up a dirty worktree and never deletes non-pr/ branches.
    let worktree_force = temp.path().join("worktrees").join("force-demo");
    local_repo
        .add_worktree("custom-keep", &worktree_force, &fetched_v2)
        .expect("add non-pr worktree");
    std::fs::write(worktree_force.join("feature.txt"), "dirty\n").expect("dirty force");
    local_repo
        .remove_worktree(&worktree_force, Some("custom-keep"), true)
        .expect("force remove");
    assert!(!worktree_force.exists());
    assert!(
        local_repo
            .branches()
            .expect("branches")
            .contains(&"custom-keep".to_owned())
    );
}

#[test]
fn git_cache_evict_removes_managed_worktrees_alongside_mirror() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server_repo = bare_server(temp.path(), "npub1evict", "repo");

    let (work_dir, work_repo) = fixture(&[("a.txt", b"one")]);
    commit_all(&work_repo, "initial");
    let base_url = format!("file://{}", temp.path().display());
    Repo::open(work_dir.path())
        .expect("open")
        .push_all(&base_url, "npub1evict", "repo", false, None)
        .expect("push");

    let cache =
        GitCache::with_worktrees_root(temp.path().join("repos"), temp.path().join("worktrees"));
    let addr = RepoAddr::new(Keys::generate().public_key(), "repo");
    let clone_url = format!("file://{}", server_repo.display());
    let mirror = cache
        .ensure_clone(&addr, &[&clone_url], None)
        .expect("ensure_clone");
    let head = mirror.head().expect("head");

    let wt_path = cache.pr_worktree_path(&addr, "pr/demo-12345678");
    mirror
        .add_worktree("pr/demo-12345678", &wt_path, &head)
        .expect("add worktree");
    assert!(cache.repo_path(&addr).is_dir());
    assert!(wt_path.is_dir());

    cache.evict(&addr);

    assert!(!cache.repo_path(&addr).exists());
    assert!(!cache.worktrees_dir(&addr).exists());
}
