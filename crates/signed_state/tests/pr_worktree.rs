#![cfg(not(target_arch = "wasm32"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use nostr::prelude::*;
use signed_core::{Announcement, RepoAddr};
use signed_git::{GitCache, Repo};
use signed_state::{PrCheckoutSpec, RepoStore};

static CACHE_DIR: LazyLock<tempfile::TempDir> = LazyLock::new(|| {
    let dir = tempfile::tempdir().expect("cache tempdir");
    GitCache::install_global_with_worktrees(dir.path().join("repos"), dir.path().join("worktrees"));
    dir
});

fn init_test_cache() -> &'static tempfile::TempDir {
    &CACHE_DIR
}

fn git_run(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn configure_identity(dir: &Path) {
    git_run(dir, &["config", "user.name", "Signed Test"]);
    git_run(dir, &["config", "user.email", "test@signed.local"]);
}

fn bare_remote(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(format!("{name}.git"));
    std::fs::create_dir_all(&path).expect("mkdir bare");
    git_run(&path, &["init", "--bare", "-q"]);
    path
}

fn build_announcement(owner: &Keys, id: &str, clone_url: &Url) -> Announcement {
    let event = EventBuilder::new(Kind::GitRepoAnnouncement)
        .tag(["d", id])
        .tag(["name", id])
        .tag(["clone", clone_url.as_str()])
        .finalize(owner)
        .expect("sign announcement");
    Announcement::from_event(&event).expect("parse announcement")
}

#[test]
fn commit_pr_prefers_local_checkout_and_falls_back_to_mirror() {
    let _cache_guard = init_test_cache();
    let temp = tempfile::tempdir().expect("tempdir");

    let remote_dir = bare_remote(temp.path(), "origin");
    let remote_url = Url::parse(&format!("file://{}", remote_dir.display())).expect("remote url");

    let author_dir = temp.path().join("author");
    let base_commit = Repo::init(&author_dir, "Demo", "desc").expect("init");
    configure_identity(&author_dir);
    let author_repo = Repo::open(&author_dir).expect("open author");
    author_repo
        .push_ref(remote_url.as_str(), &base_commit, "refs/heads/main", None)
        .expect("push main");

    // Local checkout only has main initially.
    let local_dir = temp.path().join("local");
    Repo::clone(&[remote_url.as_str()], &local_dir, None).expect("clone local");

    // Contributor creates PR commit v1 and pushes refs/nostr/<pr_id>.
    std::fs::write(author_dir.join("pr.txt"), "v1\n").expect("write v1");
    git_run(&author_dir, &["add", "."]);
    git_run(&author_dir, &["commit", "-q", "-m", "PR commit v1"]);
    let commit_v1 = author_repo.head().expect("v1 head");

    let owner = Keys::generate();
    let contributor = Keys::generate();
    let addr = RepoAddr::new(owner.public_key(), "demo");
    let announcement = build_announcement(&owner, "demo", &remote_url);

    let pr_root = EventBuilder::new(Kind::GitPullRequest)
        .content("Adds pr.txt")
        .tag(Nip01Tag::coordinate(addr.clone().into()))
        .tag(["subject", "Add pr file"])
        .tag(["c", commit_v1.as_str()])
        .tag(["branch-name", "feat/pr-file"])
        .tag(["clone", remote_url.as_str()])
        .finalize(&contributor)
        .expect("sign pr root");

    author_repo
        .push_ref(
            remote_url.as_str(),
            &commit_v1,
            &format!("refs/nostr/{}", pr_root.id.to_hex()),
            None,
        )
        .expect("push pr v1 ref");

    let spec_v1 = PrCheckoutSpec::from_events(
        &pr_root,
        std::slice::from_ref(&pr_root),
        &[],
        Some(&announcement),
        Some("main"),
    );
    assert!(spec_v1.patch.is_none());

    // Local checkout path is preferred when provided.
    let local_wt = RepoStore::checkout_pr_worktree_blocking(
        &addr,
        &spec_v1,
        Some(&local_dir),
        None,
        false,
        None,
    )
    .expect("checkout in local repo");

    assert!(!local_wt.mirror_backed);
    assert!(!local_wt.is_main);
    assert!(!local_wt.dirty);
    assert_eq!(local_wt.head.as_deref(), Some(commit_v1.as_str()));
    assert_eq!(
        local_wt.base_repo.canonicalize().expect("canon base"),
        local_dir.canonicalize().expect("canon local")
    );
    assert_eq!(
        std::fs::read_to_string(local_wt.path.join("pr.txt")).expect("read v1"),
        "v1\n"
    );

    let inspected = RepoStore::inspect_pr_worktree_blocking(
        &addr,
        &spec_v1.branch,
        std::slice::from_ref(&local_dir),
    )
    .expect("inspect local worktree");
    assert_eq!(inspected.branch, spec_v1.branch);
    assert!(!inspected.mirror_backed);

    // Push PR update v2 and update the existing worktree in place.
    std::fs::write(author_dir.join("pr.txt"), "v2\n").expect("write v2");
    git_run(&author_dir, &["add", "."]);
    git_run(&author_dir, &["commit", "-q", "-m", "PR commit v2"]);
    let commit_v2 = author_repo.head().expect("v2 head");

    let pr_update = EventBuilder::new(Kind::GitPullRequestUpdate)
        .tag(["E", &pr_root.id.to_hex()])
        .tag(["c", commit_v2.as_str()])
        .tag(["clone", remote_url.as_str()])
        .finalize(&contributor)
        .expect("sign pr update");

    author_repo
        .push_ref(
            remote_url.as_str(),
            &commit_v2,
            &format!("refs/nostr/{}", pr_update.id.to_hex()),
            None,
        )
        .expect("push pr v2 ref");

    let events = vec![pr_root.clone(), pr_update];
    let spec_v2 =
        PrCheckoutSpec::from_events(&pr_root, &events, &[], Some(&announcement), Some("main"));
    assert_eq!(spec_v2.tip.as_deref(), Some(commit_v2.as_str()));

    let updated = RepoStore::checkout_pr_worktree_blocking(
        &addr,
        &spec_v2,
        Some(&local_dir),
        None,
        true,
        None,
    )
    .expect("update worktree");
    assert_eq!(updated.head.as_deref(), Some(commit_v2.as_str()));
    assert_eq!(
        std::fs::read_to_string(updated.path.join("pr.txt")).expect("read v2"),
        "v2\n"
    );

    // Clean up local worktree before testing mirror fallback for a fresh repo address.
    Repo::open(&local_dir)
        .expect("open local")
        .remove_worktree(&updated.path, Some(&updated.branch), false)
        .expect("remove local worktree");

    // Mirror fallback when no local checkout exists.
    let mirror_addr = RepoAddr::new(Keys::generate().public_key(), "demo-mirror");
    let mirror_wt =
        RepoStore::checkout_pr_worktree_blocking(&mirror_addr, &spec_v2, None, None, false, None)
            .expect("mirror fallback checkout");

    assert!(mirror_wt.mirror_backed);
    assert!(!mirror_wt.is_main);
    assert_eq!(mirror_wt.head.as_deref(), Some(commit_v2.as_str()));
    assert_eq!(
        mirror_wt.path.canonicalize().expect("canon mirror wt"),
        GitCache::global()
            .pr_worktree_path(&mirror_addr, &spec_v2.branch)
            .canonicalize()
            .expect("canon expected wt")
    );

    let inspected_mirror =
        RepoStore::inspect_pr_worktree_blocking(&mirror_addr, &spec_v2.branch, &[])
            .expect("inspect mirror worktree");
    assert!(inspected_mirror.mirror_backed);

    Repo::open(&mirror_wt.base_repo)
        .expect("open mirror")
        .remove_worktree(&mirror_wt.path, Some(&mirror_wt.branch), false)
        .expect("remove mirror worktree");
}

#[test]
fn patch_pr_applies_in_worktree_rolls_back_on_conflict_and_ignores_plain_prose() {
    let _cache_guard = init_test_cache();
    let temp = tempfile::tempdir().expect("tempdir");

    let source_dir = temp.path().join("source");
    let base_commit = Repo::init(&source_dir, "PatchRepo", "desc").expect("init");
    configure_identity(&source_dir);
    let source_repo = Repo::open(&source_dir).expect("open source");

    let local_dir = temp.path().join("local");
    git_run(
        temp.path(),
        &[
            "clone",
            "-q",
            source_dir.to_str().expect("source utf8"),
            local_dir.to_str().expect("local utf8"),
        ],
    );
    configure_identity(&local_dir);

    // Create a clean patch series on top of base_commit.
    std::fs::write(source_dir.join("patched.txt"), "hello patch\n").expect("write patched");
    git_run(&source_dir, &["add", "."]);
    git_run(&source_dir, &["commit", "-q", "-m", "Add patched file"]);
    let good_patch = source_repo
        .format_patch_between(&base_commit, "HEAD")
        .expect("format good patch");

    // Create a conflicting patch against a different README.md line.
    git_run(&source_dir, &["checkout", "-q", &base_commit]);
    std::fs::write(source_dir.join("README.md"), "base variant\n").expect("write base");
    git_run(&source_dir, &["add", "."]);
    git_run(&source_dir, &["commit", "-q", "-m", "Divergent base"]);
    let divergent_base = source_repo.head().expect("divergent base");
    std::fs::write(source_dir.join("README.md"), "conflicting edit\n").expect("write conflict");
    git_run(&source_dir, &["add", "."]);
    git_run(&source_dir, &["commit", "-q", "-m", "Conflicting patch"]);
    let bad_patch = source_repo
        .format_patch_between(&divergent_base, "HEAD")
        .expect("format bad patch");

    let owner = Keys::generate();
    let contributor = Keys::generate();
    let addr = RepoAddr::new(owner.public_key(), "patch-repo");

    // 1. Plain prose in PR content must never be treated as an mbox patch.
    let prose_pr = EventBuilder::new(Kind::GitPullRequest)
        .content("Please merge this change, it improves logging.")
        .tag(["subject", "Prose only"])
        .finalize(&contributor)
        .expect("sign prose pr");

    let prose_spec = PrCheckoutSpec::from_events(
        &prose_pr,
        std::slice::from_ref(&prose_pr),
        &[],
        None,
        Some("main"),
    );
    assert!(prose_spec.patch.is_none());
    let prose_err = RepoStore::checkout_pr_worktree_blocking(
        &addr,
        &prose_spec,
        Some(&local_dir),
        None,
        false,
        None,
    )
    .expect_err("prose-only PR must fail");
    assert!(
        prose_err
            .to_string()
            .contains("neither a commit nor patches")
    );

    // 2. Patch-backed PR linked via Kind::GitPatch applies into a linked worktree.
    let patch_event = EventBuilder::new(Kind::GitPatch)
        .content(&good_patch)
        .finalize(&contributor)
        .expect("sign patch");
    let patch_pr = EventBuilder::new(Kind::GitPullRequest)
        .content("Description prose")
        .tag(["e", &patch_event.id.to_hex()])
        .tag(["subject", "Apply patch series"])
        .tag(["merge-base", base_commit.as_str()])
        .finalize(&contributor)
        .expect("sign patch pr");

    let patch_spec = PrCheckoutSpec::from_events(
        &patch_pr,
        std::slice::from_ref(&patch_pr),
        std::slice::from_ref(&patch_event),
        None,
        Some("main"),
    );
    assert!(patch_spec.patch.is_some());

    let custom_wt_path = temp.path().join("wt-good-patch");
    let applied = RepoStore::checkout_pr_worktree_blocking(
        &addr,
        &patch_spec,
        Some(&local_dir),
        Some(&custom_wt_path),
        false,
        None,
    )
    .expect("patch checkout");

    assert_eq!(
        std::fs::read_to_string(applied.path.join("patched.txt")).expect("read patched"),
        "hello patch\n"
    );
    assert!(!applied.dirty);
    assert_ne!(applied.head.as_deref(), Some(base_commit.as_str()));

    // 3. Conflicting patch rolls back cleanly, leaving neither worktree dir nor pr/ branch.
    let bad_patch_event = EventBuilder::new(Kind::GitPatch)
        .content(&bad_patch)
        .finalize(&contributor)
        .expect("sign bad patch");
    let bad_pr = EventBuilder::new(Kind::GitPullRequest)
        .content("Conflicting PR")
        .tag(["e", &bad_patch_event.id.to_hex()])
        .tag(["subject", "Broken patch"])
        .tag(["merge-base", base_commit.as_str()])
        .finalize(&contributor)
        .expect("sign bad pr");

    let bad_spec = PrCheckoutSpec::from_events(
        &bad_pr,
        std::slice::from_ref(&bad_pr),
        std::slice::from_ref(&bad_patch_event),
        None,
        Some("main"),
    );

    let bad_wt_path = temp.path().join("wt-bad-patch");
    RepoStore::checkout_pr_worktree_blocking(
        &addr,
        &bad_spec,
        Some(&local_dir),
        Some(&bad_wt_path),
        false,
        None,
    )
    .expect_err("conflicting patch must fail");

    assert!(!bad_wt_path.exists());
    let local_repo = Repo::open(&local_dir).expect("open local");
    assert!(
        local_repo
            .worktree_for_branch(&bad_spec.branch)
            .expect("worktree_for_branch")
            .is_none()
    );
    assert!(
        !local_repo
            .branches()
            .expect("branches")
            .contains(&bad_spec.branch)
    );
}
