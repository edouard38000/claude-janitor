//! Guard table tests. Every fixture lives in a `tempfile` dir that stands in
//! for the home directory; nothing touches the real home or caches.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use claude_janitor::guard::{Guard, Refusal};

struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    guard: Guard,
}

fn uid() -> u32 {
    rustix::process::getuid().as_raw()
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    // Canonicalise: on macOS tempdirs live under /var -> /private/var.
    let base = tmp.path().canonicalize().unwrap();
    let home = base.join("home");
    for d in [
        ".cache/uv/archive-v0/abc",
        ".npm/_cacache",
        "Library/Caches/pip/http-v2/a",
        "Movies",
        "Documents",
        "Desktop",
        "Downloads",
        "Pictures",
        "Music",
        "Library/Mobile Documents/com~apple~CloudDocs",
        ".claude/projects/p1",
        "code/repo/.git",
        "elsewhere",
    ] {
        fs::create_dir_all(home.join(d)).unwrap();
    }
    fs::create_dir_all(base.join(format!("tmp/claude-{}/proj/sess", uid()))).unwrap();
    let guard = Guard::builtin(&home, &base.join("tmp"), uid());
    Fixture {
        _tmp: tmp,
        home,
        guard,
    }
}

fn touch(p: &Path) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, b"x").unwrap();
}

#[derive(Debug)]
enum Want {
    Accept,
    Denylisted,
    Outside,
    Escape,
    Root,
    Git,
    ParentComponent,
    NotAbsolute,
}

fn assert_case(guard: &Guard, path: &Path, want: Want) {
    let got = guard.check(path);
    let ok = matches!(
        (&want, &got),
        (Want::Accept, Ok(_))
            | (Want::Denylisted, Err(Refusal::Denylisted(_)))
            | (Want::Outside, Err(Refusal::OutsideAllowlist))
            | (Want::Escape, Err(Refusal::SymlinkEscape(_)))
            | (Want::Root, Err(Refusal::AllowRoot))
            | (Want::Git, Err(Refusal::ContainsGit(_)))
            | (Want::ParentComponent, Err(Refusal::ParentComponent))
            | (Want::NotAbsolute, Err(Refusal::NotAbsolute))
    );
    assert!(ok, "{}: wanted {want:?}, got {got:?}", path.display());
}

#[test]
fn denylisted_paths_are_refused() {
    let f = fixture();
    let h = &f.home;
    let cases = [
        "Movies",
        "Documents",
        "Desktop",
        "Downloads",
        "Pictures",
        "Music",
        "Library/Mobile Documents",
        "Library/Mobile Documents/com~apple~CloudDocs",
        ".claude/projects",
        ".claude/projects/p1",
    ];
    for c in cases {
        assert_case(&f.guard, &h.join(c), Want::Denylisted);
    }
    // A file inside a denylisted dir.
    let film = h.join("Movies/film.mov");
    touch(&film);
    assert_case(&f.guard, &film, Want::Denylisted);
}

#[test]
fn paths_outside_the_allowlist_are_refused() {
    let f = fixture();
    let h = &f.home;
    touch(&h.join("elsewhere/file"));
    touch(&h.join(".cache/other-tool/blob"));
    for p in [
        h.clone(),
        h.join("elsewhere"),
        h.join("elsewhere/file"),
        h.join(".cache"),
        h.join(".cache/other-tool/blob"),
        h.join("Library/Caches"),
        PathBuf::from("/"),
    ] {
        assert_case(&f.guard, &p, Want::Outside);
    }
}

#[test]
fn the_allow_roots_themselves_are_refused() {
    let f = fixture();
    let h = &f.home;
    for p in [
        h.join(".cache/uv"),
        h.join(".npm/_cacache"),
        h.join("Library/Caches/pip"),
    ] {
        assert_case(&f.guard, &p, Want::Root);
    }
}

#[test]
fn symlink_escapes_are_refused() {
    let f = fixture();
    let h = &f.home;
    let secret = h.join("elsewhere/secret");
    touch(&secret);
    let doc = h.join("Documents/thesis.pdf");
    touch(&doc);

    // Leaf symlink inside an allow root pointing out of it.
    let leaf = h.join("Library/Caches/pip/http-v2/a/link");
    symlink(&secret, &leaf).unwrap();
    // Leaf symlink pointing at a denylisted file.
    let leaf_doc = h.join("Library/Caches/pip/http-v2/a/doc-link");
    symlink(&doc, &leaf_doc).unwrap();
    // Parent directory symlinked out of the root.
    let dir_link = h.join(".cache/uv/archive-v0/escape");
    symlink(h.join("elsewhere"), &dir_link).unwrap();
    // Symlinked directory pointing into Documents.
    let docs_link = h.join(".npm/_cacache/docs");
    symlink(h.join("Documents"), &docs_link).unwrap();

    assert_case(&f.guard, &leaf, Want::Escape);
    assert_case(&f.guard, &leaf_doc, Want::Escape);
    assert_case(&f.guard, &dir_link, Want::Escape);
    assert_case(&f.guard, &dir_link.join("secret"), Want::Escape);
    assert_case(&f.guard, &docs_link, Want::Escape);
    assert_case(&f.guard, &docs_link.join("thesis.pdf"), Want::Escape);
}

/// #35: a path that leaves its root through a symlink into another allowed
/// root is an escape, not an entry of the other root.
#[test]
fn a_symlink_from_one_root_into_another_is_an_escape() {
    let f = fixture();
    let h = &f.home;
    touch(&h.join(".cache/torch/y/x"));
    symlink(h.join(".cache/torch/y"), h.join(".cache/uv/a")).unwrap();
    let guard = Guard::builtin(&f.home, &f.home.parent().unwrap().join("tmp"), uid());
    assert_case(&guard, &h.join(".cache/uv/a/x"), Want::Escape);
    // The link itself is a leaf, never followed: unlinking it is fine.
    assert_case(&guard, &h.join(".cache/uv/a"), Want::Accept);
    // A root that is itself a symlink into another root doesn't leave itself.
    touch(&h.join(".cache/torch/hub/m"));
    fs::remove_dir_all(h.join(".cache/uv")).unwrap();
    symlink(h.join(".cache/torch/hub"), h.join(".cache/uv")).unwrap();
    let guard = Guard::builtin(&f.home, &f.home.parent().unwrap().join("tmp"), uid());
    assert_case(&guard, &h.join(".cache/uv/m"), Want::Accept);
    // Nor does a path with no symlink on it, below the dir that root resolves to.
    assert_case(&guard, &h.join(".cache/torch/hub/m"), Want::Accept);
}

/// #35, narrowed: a config root that is a symlink out of its built-in root
/// (`~/code/link` to `~/.cache/torch`) doesn't let a path leave `~/code`
/// with it. The smallest input `narrowing_never_widens` found.
#[test]
fn a_narrowed_root_symlinked_into_another_root_is_an_escape() {
    let f = fixture();
    let h = &f.home;
    touch(&h.join(".cache/torch/sub/target/x"));
    symlink(h.join(".cache/torch"), h.join("code/link")).unwrap();
    let guard = Guard::builtin(&f.home, &f.home.parent().unwrap().join("tmp"), uid());
    let narrowed = guard.clone().narrowed(Some(&[h.join("code/link")]), &[]);
    for g in [&guard, &narrowed] {
        assert_case(g, &h.join("code/link/sub/target"), Want::Escape);
    }
}

#[test]
fn parent_components_and_relative_paths_are_refused() {
    let f = fixture();
    let h = &f.home;
    assert_case(
        &f.guard,
        &h.join(".cache/uv/../../Documents"),
        Want::ParentComponent,
    );
    assert_case(&f.guard, Path::new(".cache/uv/x"), Want::NotAbsolute);
}

#[test]
fn git_working_trees_are_refused() {
    let f = fixture();
    let h = &f.home;
    // A cache dir containing .git deep inside.
    let deep = h.join(".cache/uv/archive-v0/withgit");
    fs::create_dir_all(deep.join("pkg/src/.git")).unwrap();
    touch(&deep.join("pkg/src/main.py"));
    // A dir whose ancestor (below the root) holds .git.
    let anc = h.join(".cache/uv/archive-v0/clone");
    fs::create_dir_all(anc.join(".git")).unwrap();
    touch(&anc.join("sub/file.py"));
    // `.git` as a file (worktrees and submodules use a .git file).
    let gitfile = h.join(".npm/_cacache/wt");
    touch(&gitfile.join(".git"));

    assert_case(&f.guard, &deep, Want::Git);
    assert_case(&f.guard, &anc, Want::Git);
    assert_case(&f.guard, &anc.join("sub"), Want::Git);
    assert_case(&f.guard, &anc.join("sub/file.py"), Want::Git);
    assert_case(&f.guard, &anc.join(".git"), Want::Git);
    assert_case(&f.guard, &gitfile, Want::Git);
    // A real git repo outside every root is outside first.
    assert_case(&f.guard, &h.join("code/repo"), Want::Outside);
}

#[test]
fn allowlisted_cache_entries_are_accepted() {
    let f = fixture();
    let h = &f.home;
    let pip_file = h.join("Library/Caches/pip/http-v2/a/b/blob");
    touch(&pip_file);
    let uv_dir = h.join(".cache/uv/archive-v0/abc");
    touch(&uv_dir.join("lib.py"));
    let npm_file = h.join(".npm/_cacache/content-v2/sha512/aa");
    touch(&npm_file);
    let scratch = h
        .parent()
        .unwrap()
        .join(format!("tmp/claude-{}/proj/sess", uid()));
    touch(&scratch.join("notes.md"));
    // A symlink inside a root that points inside the same root is fine.
    let inner = h.join(".cache/uv/archive-v0/inner-link");
    symlink(&uv_dir, &inner).unwrap();

    for p in [&pip_file, &uv_dir, &npm_file, &scratch, &inner] {
        assert_case(&f.guard, p, Want::Accept);
    }
    // The resolved path is returned.
    assert_eq!(f.guard.check(&pip_file).unwrap(), pip_file);
}

#[test]
fn scratch_root_of_another_uid_is_outside() {
    let f = fixture();
    let other = f
        .home
        .parent()
        .unwrap()
        .join(format!("tmp/claude-{}/proj", uid() + 1));
    fs::create_dir_all(&other).unwrap();
    assert_case(&f.guard, &other, Want::Outside);
}

#[test]
fn config_can_only_narrow() {
    let f = fixture();
    let h = &f.home;
    let pip_file = h.join("Library/Caches/pip/http-v2/a/blob");
    touch(&pip_file);
    let uv_file = h.join(".cache/uv/archive-v0/abc/x");
    touch(&uv_file);
    let elsewhere = h.join("elsewhere/file");
    touch(&elsewhere);

    // Narrow to pip only; an attempt to widen to ~/elsewhere is dropped.
    let narrowed = f.guard.clone().narrowed(
        Some(&[h.join("Library/Caches/pip"), h.join("elsewhere")]),
        &[],
    );
    assert_case(&narrowed, &pip_file, Want::Accept);
    assert_case(&narrowed, &uv_file, Want::Outside);
    assert_case(&narrowed, &elsewhere, Want::Outside);

    // A narrower root inside a built-in root is kept as given.
    let sub = f
        .guard
        .clone()
        .narrowed(Some(&[h.join(".cache/uv/archive-v0")]), &[]);
    assert_case(&sub, &uv_file, Want::Accept);
    assert_case(&sub, &pip_file, Want::Outside);

    // An empty allow list means nothing is deletable.
    let none = f.guard.clone().narrowed(Some(&[]), &[]);
    assert!(none.allow_roots().is_empty());
    assert_case(&none, &pip_file, Want::Outside);

    // Extra deny entries are honoured.
    let denied = f
        .guard
        .clone()
        .narrowed(None, &[h.join(".cache/uv/archive-v0")]);
    assert_case(&denied, &uv_file, Want::Denylisted);
    assert_case(&denied, &pip_file, Want::Accept);
}

/// #32: a config root below a `.git` must not hide that `.git`. The smallest
/// input `narrowing_never_widens` found.
#[test]
fn narrowing_below_a_git_still_sees_it() {
    let f = fixture();
    let h = &f.home;
    let leaf = h.join("Library/Caches/pip/.git/target/target");
    fs::create_dir_all(&leaf).unwrap();
    assert_case(&f.guard, &leaf, Want::Git);
    let narrowed = f
        .guard
        .clone()
        .narrowed(Some(&[h.join("Library/Caches/pip/.git/target")]), &[]);
    assert_case(&narrowed, &leaf, Want::Git);

    // A sibling `.git` between the config root and the built-in root.
    fs::create_dir_all(h.join(".cache/uv/a/.git")).unwrap();
    let file = h.join(".cache/uv/a/b/f");
    touch(&file);
    assert_case(&f.guard, &file, Want::Git);
    let narrowed = f
        .guard
        .clone()
        .narrowed(Some(&[h.join(".cache/uv/a/b")]), &[]);
    assert_case(&narrowed, &file, Want::Git);

    // Narrowing twice still walks up to the built-in root.
    let twice = f
        .guard
        .clone()
        .narrowed(Some(&[h.join(".cache/uv/a")]), &[])
        .narrowed(Some(&[h.join(".cache/uv/a/b")]), &[]);
    assert_case(&twice, &file, Want::Git);
}

#[test]
fn remove_never_follows_symlinks_and_counts_allocated_bytes() {
    let f = fixture();
    let h = &f.home;
    let outside = h.join("elsewhere/keep.bin");
    fs::write(&outside, vec![7u8; 128 * 1024]).unwrap();
    let dir = h.join(".cache/uv/archive-v0/abc");
    fs::write(dir.join("big.bin"), vec![1u8; 256 * 1024]).unwrap();
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("sub/more.bin"), vec![2u8; 64 * 1024]).unwrap();
    // A symlink inside the tree pointing at a file inside the same root, and
    // symlinks pointing out of the root (a file and a whole directory).
    symlink(dir.join("big.bin"), dir.join("sub/alias")).unwrap();
    symlink(&outside, dir.join("sub/out-file")).unwrap();
    symlink(h.join("elsewhere"), dir.join("out-dir")).unwrap();
    symlink(h.join("Documents"), dir.join("sub/docs")).unwrap();
    let doc_kept = h.join("Documents/kept.txt");
    touch(&doc_kept);

    let expected = f.guard.size_on_disk(&dir).unwrap();
    assert!(expected >= 256 * 1024, "allocated size {expected}");
    let freed = f.guard.remove(&dir).unwrap();
    assert_eq!(freed, expected);
    assert!(!dir.exists());
    assert_eq!(fs::read(&outside).unwrap().len(), 128 * 1024);
    assert!(h.join("elsewhere").is_dir());
    assert!(doc_kept.exists());

    // Refused paths are left in place.
    let doc = h.join("Documents/thesis.pdf");
    touch(&doc);
    assert!(f.guard.remove(&doc).is_err());
    assert!(doc.exists());
}

#[test]
fn removing_a_symlink_removes_only_the_link() {
    let f = fixture();
    let h = &f.home;
    let target = h.join(".cache/uv/archive-v0/abc/target");
    touch(&target);
    let link = h.join(".cache/uv/archive-v0/link");
    symlink(&target, &link).unwrap();
    f.guard.remove(&link).unwrap();
    assert!(fs::symlink_metadata(&link).is_err());
    assert!(target.exists());
}

#[test]
fn hard_links_count_zero_bytes() {
    let f = fixture();
    let h = &f.home;
    let a = h.join(".cache/uv/archive-v0/abc/a.bin");
    fs::write(&a, vec![1u8; 64 * 1024]).unwrap();
    let b = h.join(".cache/uv/archive-v0/abc/b.bin");
    fs::hard_link(&a, &b).unwrap();
    assert_eq!(f.guard.remove(&b).unwrap(), 0);
    assert!(a.exists());
    assert!(f.guard.remove(&a).unwrap() >= 64 * 1024);
}

/// Makes symlinks in a fixture, given (home, base).
type LinkFn = dyn Fn(&Path, &Path);

/// Build a Guard whose roots are symlinks to dangerous places.
fn guard_with_symlinked_roots(link: impl Fn(&Path, &Path)) -> (tempfile::TempDir, PathBuf, Guard) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let home = base.join("home");
    fs::create_dir_all(home.join("Documents")).unwrap();
    fs::create_dir_all(home.join(".ssh")).unwrap();
    fs::create_dir_all(base.join("tmp")).unwrap();
    link(&home, &base);
    let guard = Guard::builtin(&home, &base.join("tmp"), uid());
    (tmp, home, guard)
}

#[test]
fn a_root_symlinked_to_home_or_the_denylist_is_dropped() {
    let cases: Vec<Box<LinkFn>> = vec![
        // Scratch root pre-created in a world-writable dir as a link to ~.
        Box::new(|home, base| symlink(home, base.join(format!("tmp/claude-{}", uid()))).unwrap()),
        // ~/.cache/uv linked to ~.
        Box::new(|home, _| {
            fs::create_dir_all(home.join(".cache")).unwrap();
            symlink(home, home.join(".cache/uv")).unwrap()
        }),
        // ~/Library/Caches/pip linked to the parent of ~ (like /Users).
        Box::new(|home, base| {
            fs::create_dir_all(home.join("Library/Caches")).unwrap();
            symlink(base, home.join("Library/Caches/pip")).unwrap()
        }),
        // ~/.npm/_cacache linked into ~/Documents.
        Box::new(|home, _| {
            fs::create_dir_all(home.join(".npm")).unwrap();
            symlink(home.join("Documents"), home.join(".npm/_cacache")).unwrap()
        }),
    ];
    for (i, link) in cases.into_iter().enumerate() {
        let (_tmp, home, guard) = guard_with_symlinked_roots(link);
        let key = home.join(".ssh/id_ed25519");
        touch(&key);
        let doc = home.join("Documents/thesis.pdf");
        touch(&doc);
        for r in guard.allow_roots() {
            assert!(
                !home.starts_with(r) && !r.starts_with(home.join("Documents")),
                "case {i}: unsafe root {}",
                r.display()
            );
        }
        assert!(guard.check(&key).is_err(), "case {i}: ssh key accepted");
        assert!(guard.check(&doc).is_err(), "case {i}: document accepted");
    }
}

#[test]
fn a_scratch_root_that_is_a_file_is_dropped() {
    let (_tmp, home, guard) = guard_with_symlinked_roots(|_, base| {
        fs::write(base.join(format!("tmp/claude-{}", uid())), b"x").unwrap()
    });
    let scratch = home.parent().unwrap().join(format!("tmp/claude-{}", uid()));
    assert!(!guard.allow_roots().iter().any(|r| r == &scratch));
}

#[test]
fn narrowing_to_home_or_root_is_dropped() {
    let f = fixture();
    let narrowed = f
        .guard
        .clone()
        .narrowed(Some(&[PathBuf::from("/"), f.home.clone()]), &[]);
    assert!(narrowed.allow_roots().is_empty());
}

#[test]
fn extra_deny_inside_a_root_only_carves_it_out() {
    let f = fixture();
    let h = &f.home;
    let wheel = h.join("Library/Caches/pip/wheels/x/old.whl");
    touch(&wheel);
    let http = h.join("Library/Caches/pip/http-v2/a/blob");
    touch(&http);
    let g = f
        .guard
        .clone()
        .narrowed(None, &[h.join("Library/Caches/pip/wheels")]);
    assert!(g.allow_roots().contains(&h.join("Library/Caches/pip")));
    assert_case(&g, &wheel, Want::Denylisted);
    assert_case(&g, &http, Want::Accept);
    // An extra deny covering a whole root removes that root.
    let g = f.guard.clone().narrowed(None, &[h.join("Library/Caches")]);
    assert!(!g.allow_roots().contains(&h.join("Library/Caches/pip")));
    assert!(g.allow_roots().contains(&h.join(".cache/uv")));
}

/// Run git in `dir`, with no global or system config, and assert it worked.
fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A Rust crate in a git repo at `dir`: `Cargo.toml`, `src/main.rs`, a
/// `.gitignore` with `ignore` in it, and a built `target/`.
fn crate_repo(dir: &Path, ignore: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    touch(&dir.join("Cargo.toml"));
    touch(&dir.join("src/main.rs"));
    fs::write(dir.join(".gitignore"), ignore).unwrap();
    let target = dir.join("target");
    fs::write(
        {
            fs::create_dir_all(target.join("debug")).unwrap();
            target.join("debug/app")
        },
        vec![7u8; 32 * 1024],
    )
    .unwrap();
    target
}

#[test]
fn an_ignored_target_next_to_cargo_toml_under_code_is_accepted() {
    let f = fixture();
    let h = &f.home;
    let target = crate_repo(&h.join("code/app"), "/target\n");
    assert_case(&f.guard, &target, Want::Accept);
    assert_eq!(f.guard.check(&target).unwrap(), target);

    // A linked worktree (whose `.git` is a file) with its own target/.
    let main = h.join("code/app");
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "init"]);
    let wt = h.join("code/wt-app-1");
    git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    fs::create_dir_all(wt.join("target/release")).unwrap();
    touch(&wt.join("target/release/app"));
    assert_case(&f.guard, &wt.join("target"), Want::Accept);

    // A nested workspace member's target/ is covered by a `target` pattern.
    let nested = crate_repo(&h.join("code/ws"), "target\n");
    let member = h.join("code/ws/crates/core");
    touch(&member.join("Cargo.toml"));
    fs::create_dir_all(member.join("target")).unwrap();
    assert_case(&f.guard, &nested, Want::Accept);
    assert_case(&f.guard, &member.join("target"), Want::Accept);

    // Removal frees the target/ and leaves the crate alone.
    assert!(f.guard.remove(&target).unwrap() >= 32 * 1024);
    assert!(!target.exists());
    assert!(main.join("Cargo.toml").exists() && main.join("src/main.rs").exists());
    assert!(main.join(".git").is_dir());
    f.guard.remove(&wt.join("target")).unwrap();
    assert!(wt.join(".git").is_file() && wt.join("Cargo.toml").exists());
}

fn assert_not_target(guard: &Guard, path: &Path) {
    let got = guard.check(path);
    assert!(
        matches!(got, Err(Refusal::NotBuildTarget(_))),
        "{}: got {got:?}",
        path.display()
    );
}

#[test]
fn everything_else_under_code_is_refused() {
    let f = fixture();
    let h = &f.home;

    // target/ without a Cargo.toml next to it.
    let no_toml = crate_repo(&h.join("code/no-toml"), "/target\n");
    fs::remove_file(h.join("code/no-toml/Cargo.toml")).unwrap();
    assert_not_target(&f.guard, &no_toml);
    // A Cargo.toml that is a directory doesn't count either.
    fs::create_dir(h.join("code/no-toml/Cargo.toml")).unwrap();
    assert_not_target(&f.guard, &no_toml);

    // A tracked target/ (ignored by a pattern, but files were force-added).
    let tracked = crate_repo(&h.join("code/tracked"), "/target\n");
    git(&h.join("code/tracked"), &["add", "-f", "target/debug/app"]);
    assert_not_target(&f.guard, &tracked);

    // A target/ that git does not ignore at all.
    let plain = crate_repo(&h.join("code/plain"), "");
    assert_not_target(&f.guard, &plain);

    // A target/ outside any git tree: not ignored by git.
    let loose = h.join("code/loose");
    touch(&loose.join("Cargo.toml"));
    fs::create_dir_all(loose.join("target")).unwrap();
    assert_not_target(&f.guard, &loose.join("target"));

    // A target/ that contains .git, as a dir or a file, at any depth.
    let gitdir = crate_repo(&h.join("code/gitdir"), "/target\n");
    fs::create_dir_all(gitdir.join("debug/build/dep/.git")).unwrap();
    assert_case(&f.guard, &gitdir, Want::Git);
    let gitfile = crate_repo(&h.join("code/gitfile"), "/target\n");
    touch(&gitfile.join(".git"));
    assert_case(&f.guard, &gitfile, Want::Git);
    assert!(f.guard.remove(&gitfile).is_err());
    assert!(gitfile.join("debug/app").exists());

    // A target/ symlinked to a directory inside the repo.
    let linked = h.join("code/linked");
    crate_repo(&linked, "/target\n");
    fs::rename(linked.join("target"), linked.join("real-target")).unwrap();
    symlink(linked.join("real-target"), linked.join("target")).unwrap();
    assert_not_target(&f.guard, &linked.join("target"));

    // A target named path inside .git, and a file named target.
    let in_dot_git = h.join("code/app/.git/target");
    crate_repo(&h.join("code/app"), "/target\n");
    touch(&h.join("code/app/.git/Cargo.toml"));
    fs::create_dir_all(&in_dot_git).unwrap();
    assert_case(&f.guard, &in_dot_git, Want::Git);
    let file = h.join("code/file-target");
    crate_repo(&file, "target\n");
    fs::remove_dir_all(file.join("target")).unwrap();
    touch(&file.join("target"));
    assert_not_target(&f.guard, &file.join("target"));

    // Any other dir or file in a git tree under ~/code, including what is
    // inside an ignored target/, and ~/code itself.
    let app = h.join("code/app");
    for p in [
        app.clone(),
        app.join("src"),
        app.join("src/main.rs"),
        app.join("Cargo.toml"),
        app.join(".git"),
        app.join("target/debug"),
        app.join("target/debug/app"),
        h.join("code/repo"),
    ] {
        assert_case(&f.guard, &p, Want::Outside);
    }
    assert_case(&f.guard, &h.join("code"), Want::Root);
    assert!(f.guard.remove(&app.join("src")).is_err());
    assert!(app.join("src/main.rs").exists());
}

#[test]
fn a_symlink_out_of_code_is_an_escape() {
    let f = fixture();
    let h = &f.home;
    let target = crate_repo(&h.join("elsewhere/app"), "/target\n");
    symlink(h.join("elsewhere/app"), h.join("code/app-link")).unwrap();
    assert_case(&f.guard, &h.join("code/app-link/target"), Want::Escape);
    assert!(target.exists());
}

#[test]
fn narrowing_to_a_dir_under_code_keeps_only_the_exception() {
    let f = fixture();
    let h = &f.home;
    let target = crate_repo(&h.join("code/app"), "/target\n");
    let g = f.guard.clone().narrowed(Some(&[h.join("code/app")]), &[]);
    assert_eq!(g.allow_roots(), &[h.join("code/app")]);
    assert_case(&g, &target, Want::Accept);
    assert_case(&g, &h.join("code/app/src"), Want::Outside);
    // Narrowing to the target/ itself leaves nothing deletable inside it.
    let g = f
        .guard
        .clone()
        .narrowed(Some(std::slice::from_ref(&target)), &[]);
    assert_case(&g, &target, Want::Root);
    assert_case(&g, &target.join("debug"), Want::Outside);
    // An extra deny entry still wins.
    let g = f.guard.clone().narrowed(None, &[h.join("code/app")]);
    assert_case(&g, &target, Want::Denylisted);
}

#[test]
fn model_cache_entries_are_accepted_and_their_roots_refused() {
    let f = fixture();
    let h = &f.home;
    let blob = h.join(".cache/huggingface/hub/models--org--m/blobs/abc123");
    touch(&blob);
    let snap = h.join(".cache/huggingface/hub/models--org--m/snapshots/rev1");
    fs::create_dir_all(&snap).unwrap();
    symlink(&blob, snap.join("model.safetensors")).unwrap();
    let ckpt = h.join(".cache/torch/hub/checkpoints/resnet.pth");
    touch(&ckpt);
    for p in [&blob, &snap, &snap.join("model.safetensors"), &ckpt] {
        assert_case(&f.guard, p, Want::Accept);
    }
    for p in [h.join(".cache/huggingface"), h.join(".cache/torch")] {
        assert_case(&f.guard, &p, Want::Root);
    }
    // A model cache cloned as a git repo is still refused.
    let repo = h.join(".cache/huggingface/hub/cloned");
    fs::create_dir_all(repo.join(".git")).unwrap();
    assert_case(&f.guard, &repo, Want::Git);
    f.guard.remove(&snap).unwrap();
    assert!(blob.exists());
}

#[test]
fn only_the_repos_own_ignore_rules_count() {
    let f = fixture();
    let h = &f.home;
    // A global excludes file that ignores `target` everywhere, as many Rust
    // developers have. Every git call in this test binary turns global
    // config off, so pointing XDG_CONFIG_HOME at it affects only the Guard.
    let xdg = h.join("xdg");
    fs::create_dir_all(xdg.join("git")).unwrap();
    fs::write(xdg.join("git/ignore"), "target\n").unwrap();
    std::env::set_var("XDG_CONFIG_HOME", &xdg);
    let plain = crate_repo(&h.join("code/plain"), "");
    assert_not_target(&f.guard, &plain);
    // .git/info/exclude is the repo's own and counts.
    fs::write(h.join("code/plain/.git/info/exclude"), "/target\n").unwrap();
    assert_case(&f.guard, &plain, Want::Accept);
}

#[test]
fn a_tracked_target_in_any_letter_case_is_refused() {
    let f = fixture();
    let h = &f.home;
    let app = h.join("code/app");
    let target = crate_repo(&app, "/target\n");
    touch(&app.join("Target/keep.rs"));
    // -f: on a case-insensitive filesystem (macOS) "/target" also ignores "Target".
    git(&app, &["add", "-f", "Target/keep.rs"]);
    assert_not_target(&f.guard, &target);
}

#[test]
fn a_narrowed_root_inside_a_repo_still_finds_the_repo() {
    let f = fixture();
    let h = &f.home;
    crate_repo(&h.join("code/ws"), "target\n");
    let member = h.join("code/ws/crates/core");
    touch(&member.join("Cargo.toml"));
    fs::create_dir_all(member.join("target")).unwrap();
    let g = f
        .guard
        .clone()
        .narrowed(Some(&[h.join("code/ws/crates")]), &[]);
    assert_case(&g, &member.join("target"), Want::Accept);
}

#[test]
fn hugging_face_tokens_and_config_are_refused() {
    let f = fixture();
    let h = &f.home;
    let token = h.join(".cache/huggingface/token");
    touch(&token);
    let stored = h.join(".cache/huggingface/stored_tokens");
    touch(&stored);
    let acc = h.join(".cache/huggingface/accelerate/default_config.yaml");
    touch(&acc);
    for p in [
        &token,
        &stored,
        &acc,
        &h.join(".cache/huggingface/accelerate"),
    ] {
        assert_case(&f.guard, p, Want::Denylisted);
    }
    let g = Guard::builtin(&f.home, &f.home.join("none"), uid());
    assert!(g.allow_roots().contains(&h.join(".cache/huggingface")));
    assert!(f.guard.remove(&token).is_err());
    assert!(token.exists());
}

/// Bug #34, the smallest input Ephyra found: the token is a symlink to a file
/// inside the Hugging Face cache. The directory holding that file (and the
/// file itself) must be refused, and removing it must keep the token's data.
#[test]
fn a_dir_holding_a_kept_files_real_target_is_refused() {
    let f = fixture();
    let hf = f.home.join(".cache/huggingface");
    let real = hf.join("Documents/sub");
    touch(&real);
    symlink(&real, hf.join("token")).unwrap();
    let guard = Guard::builtin(&f.home, &f.home.join("none"), uid());
    let dir = hf.join("Documents");
    assert!(
        matches!(guard.check(&dir), Err(Refusal::HoldsKept(_, at)) if at == real),
        "{:?}",
        guard.check(&dir)
    );
    assert!(guard.remove(&dir).is_err());
    assert!(real.exists());
    assert!(guard.check(&real).is_err());
    // The same when the token turns into a symlink after the Guard was built.
    let late = hf.join("blobs/late");
    touch(&late);
    fs::remove_file(hf.join("token")).unwrap();
    symlink(&late, hf.join("token")).unwrap();
    assert!(matches!(
        guard.check(&hf.join("blobs")),
        Err(Refusal::HoldsKept(..))
    ));
    assert!(matches!(guard.check(&late), Err(Refusal::HoldsKept(..))));
    // A sibling dir that holds no kept target is still accepted.
    touch(&hf.join("hub/models--x/blob"));
    assert!(guard.check(&hf.join("hub")).is_ok());
}

fn holds_kept(guard: &Guard, p: &Path) -> bool {
    matches!(guard.check(p), Err(Refusal::HoldsKept(..)))
}

/// Every link of the token's symlink chain is kept, so removing a dir that
/// holds a middle link can't dangle the token and free its target later.
#[test]
fn every_link_of_a_kept_symlink_chain_is_refused() {
    let f = fixture();
    let hf = f.home.join(".cache/huggingface");
    let file = hf.join("b/file");
    touch(&file);
    fs::create_dir_all(hf.join("a")).unwrap();
    symlink("../b/file", hf.join("a/link2")).unwrap();
    symlink(hf.join("a/link2"), hf.join("token")).unwrap();
    for p in ["a", "a/link2", "b", "b/file"] {
        assert!(
            holds_kept(&f.guard, &hf.join(p)),
            "{p}: {:?}",
            f.guard.check(&hf.join(p))
        );
    }
    // A loop ends its chain without refusing everything else.
    fs::remove_file(hf.join("a/link2")).unwrap();
    symlink(hf.join("token"), hf.join("a/link2")).unwrap();
    touch(&hf.join("hub/x"));
    assert!(holds_kept(&f.guard, &hf.join("a")));
    assert!(f.guard.check(&hf.join("hub")).is_ok());
}

/// A link inside the kept `accelerate` dir keeps its target.
#[test]
fn a_link_inside_kept_accelerate_keeps_its_target() {
    let f = fixture();
    let hf = f.home.join(".cache/huggingface");
    let cfg = hf.join("hub/x/cfg.yaml");
    touch(&cfg);
    fs::create_dir_all(hf.join("accelerate")).unwrap();
    symlink(&cfg, hf.join("accelerate/default_config.yaml")).unwrap();
    assert!(holds_kept(&f.guard, &hf.join("hub")));
    assert!(holds_kept(&f.guard, &cfg));
}

/// A token pointing into an ignored `target/` under ~/code keeps that
/// target, and a narrowed Guard keeps the rule.
#[test]
fn a_kept_target_inside_a_build_target_or_under_a_narrowed_guard_is_refused() {
    let f = fixture();
    let target = crate_repo(&f.home.join("code/kt"), "target/\n");
    touch(&target.join("debug/tok"));
    let hf = f.home.join(".cache/huggingface");
    fs::create_dir_all(&hf).unwrap();
    assert!(
        f.guard.check(&target).is_ok(),
        "{:?}",
        f.guard.check(&target)
    );
    symlink(target.join("debug/tok"), hf.join("token")).unwrap();
    assert!(holds_kept(&f.guard, &target));
    touch(&hf.join("hub/tok"));
    fs::remove_file(hf.join("token")).unwrap();
    symlink(hf.join("hub/tok"), hf.join("token")).unwrap();
    let narrow = f.guard.clone().narrowed(Some(&[hf.join("hub")]), &[]);
    assert!(holds_kept(&narrow, &hf.join("hub/tok")));
}

/// A kept entry that can't be resolved (here: an unreadable dir on its
/// chain) refuses every path, rather than guess where its data lies.
#[test]
fn an_unresolvable_kept_entry_fails_closed() {
    use std::os::unix::fs::PermissionsExt;
    if uid() == 0 {
        return; // root reads through mode 000
    }
    let f = fixture();
    let hf = f.home.join(".cache/huggingface");
    let locked = hf.join("locked");
    touch(&locked.join("sub"));
    symlink(locked.join("sub"), hf.join("token")).unwrap();
    touch(&hf.join("hub/x"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let got = f.guard.check(&hf.join("hub"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(got, Err(Refusal::Unresolvable(_))), "{got:?}");
}
