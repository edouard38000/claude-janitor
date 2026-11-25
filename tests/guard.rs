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
