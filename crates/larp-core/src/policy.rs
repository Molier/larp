//! Rule #1, enforced at runtime: game-derived data never lands in the repo.
//!
//! Everything larp produces from the user's files (converted assets,
//! prepared images, shader caches, crash dumps) is as much "from the game"
//! as the files themselves. Every tool that writes such output must call
//! [`ensure_outside_repo`] on the destination first.
//!
//! A destination inside a source tree is accepted only where git cannot pick
//! it up: in a directory that ignores itself with an [`IGNORE_FILE`] holding
//! [`IGNORE_ALL`]. No directory names are involved, so a checkout can hold
//! its own cache and data wherever the user points them, and anything that
//! already holds source is still refused.

use std::path::{Component, Path, PathBuf};

/// Marker file at the root of the source tree.
pub const ROOT_MARKER: &str = ".larp-root";

/// The file that makes a directory ignore itself.
pub const IGNORE_FILE: &str = ".gitignore";

/// The only pattern [`IGNORE_FILE`] may hold for the directory to count.
pub const IGNORE_ALL: &str = "*";

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error(
        "refusing to use {path} for game-derived data: it is inside the larp source tree \
         ({root}) in a directory git does not ignore. Use a location outside the repository, \
         a directory of it that does not exist yet, or one holding a .gitignore with only `*`"
    )]
    InsideRepo { path: PathBuf, root: PathBuf },
    #[error("cannot resolve {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot create {path} as a directory git ignores: {source}")]
    Claim {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Where a destination lies relative to the source trees around it.
enum Placement {
    /// Outside every source tree, or below a directory that ignores itself.
    Clear,
    /// Inside the tree at `root`, below `top`, which does not exist yet.
    Unclaimed { top: PathBuf, root: PathBuf },
    /// Inside the tree at `root`, where git would pick it up.
    Tracked { root: PathBuf },
}

/// Returns `Ok` only if git cannot pick up what is written to the directory
/// `path`.
///
/// `path` does not have to exist yet. It passes when:
/// 1. none of its ancestors contains the [`ROOT_MARKER`] file, so it is
///    outside every clone or copy of the repository; or
/// 2. a directory between it and that root (or `path` itself) ignores
///    itself; or
/// 3. its top-level directory in the tree does not exist yet. That directory
///    is then created ignoring itself, which is the one thing this function
///    writes.
pub fn ensure_outside_repo(path: &Path) -> Result<(), PolicyError> {
    match placement(path)? {
        Placement::Clear => Ok(()),
        Placement::Unclaimed { top, root } => claim(&top).or_else(|source| {
            // Another process may have created it in the meantime.
            if ignores_itself(&top) {
                Ok(())
            } else if source.kind() == std::io::ErrorKind::AlreadyExists {
                Err(PolicyError::InsideRepo {
                    path: path.to_path_buf(),
                    root,
                })
            } else {
                Err(PolicyError::Claim { path: top, source })
            }
        }),
        Placement::Tracked { root } => Err(PolicyError::InsideRepo {
            path: path.to_path_buf(),
            root,
        }),
    }
}

/// The check of [`ensure_outside_repo`] without its one write: a directory
/// that would be created ignoring itself passes.
pub fn check_outside_repo(path: &Path) -> Result<(), PolicyError> {
    match placement(path)? {
        Placement::Clear | Placement::Unclaimed { .. } => Ok(()),
        Placement::Tracked { root } => Err(PolicyError::InsideRepo {
            path: path.to_path_buf(),
            root,
        }),
    }
}

/// Walks up from `path` to the first directory that settles the question: one
/// that ignores itself, or the root of a source tree.
fn placement(path: &Path) -> Result<Placement, PolicyError> {
    let resolved = resolve(path)?;
    let mut below: Option<&Path> = None;
    for ancestor in resolved.ancestors() {
        if ancestor.join(ROOT_MARKER).is_file() {
            let root = ancestor.to_path_buf();
            return Ok(match below {
                Some(top) if std::fs::symlink_metadata(top).is_err() => Placement::Unclaimed {
                    top: top.to_path_buf(),
                    root,
                },
                _ => Placement::Tracked { root },
            });
        }
        if ignores_itself(ancestor) {
            return Ok(Placement::Clear);
        }
        below = Some(ancestor);
    }
    Ok(Placement::Clear)
}

/// Whether `dir` holds an [`IGNORE_FILE`] whose only pattern is
/// [`IGNORE_ALL`]. Any other pattern could let files back in, so it does not
/// count.
fn ignores_itself(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join(IGNORE_FILE)) else {
        return false;
    };
    let mut patterns = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    patterns.next() == Some(IGNORE_ALL) && patterns.all(|line| line == IGNORE_ALL)
}

/// Creates `top`, which must not exist, ignoring itself.
fn claim(top: &Path) -> std::io::Result<()> {
    std::fs::create_dir(top)?;
    std::fs::write(top.join(IGNORE_FILE), format!("{IGNORE_ALL}\n"))
}

/// Canonicalizes the longest existing prefix of `path` and re-appends the
/// rest, so that paths which do not exist yet can still be compared.
fn resolve(path: &Path) -> Result<PathBuf, PolicyError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| PolicyError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .join(path)
    };

    let mut existing = absolute.as_path();
    let mut rest = Vec::new();
    loop {
        match std::fs::canonicalize(existing) {
            Ok(canon) => {
                let mut out = canon;
                for component in rest.iter().rev() {
                    out.push(component);
                }
                return Ok(normalize(&out));
            }
            Err(source) => match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name.to_os_string());
                    existing = parent;
                }
                _ => {
                    return Err(PolicyError::Io {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            },
        }
    }
}

/// Removes `.` and resolves `..` lexically (only used on the non-existing tail).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory holding a source tree at `root`, removed on drop.
    struct Tree {
        base: PathBuf,
        root: PathBuf,
    }

    impl Tree {
        fn new(name: &str) -> Self {
            let base =
                std::env::temp_dir().join(format!("larp-policy-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let root = base.join("tree");
            std::fs::create_dir_all(root.join("crates")).unwrap();
            std::fs::write(root.join(ROOT_MARKER), "").unwrap();
            Tree { base, root }
        }

        fn ignore(&self, dir: &str, text: &str) -> PathBuf {
            let dir = self.root.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(IGNORE_FILE), text).unwrap();
            dir
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn refused(path: &Path) -> bool {
        matches!(
            ensure_outside_repo(path),
            Err(PolicyError::InsideRepo { .. })
        )
    }

    #[test]
    fn outside_every_tree_passes_and_writes_nothing() {
        let tree = Tree::new("outside");
        let out = tree.base.join("elsewhere").join("cache");
        ensure_outside_repo(&out).unwrap();
        assert!(!tree.base.join("elsewhere").exists());
    }

    #[test]
    fn new_top_level_directory_is_created_ignoring_itself() {
        let tree = Tree::new("claim");
        let images = tree.root.join("anything").join("images");
        ensure_outside_repo(&images).unwrap();
        let top = tree.root.join("anything");
        assert_eq!(
            std::fs::read_to_string(top.join(IGNORE_FILE)).unwrap(),
            "*\n"
        );
        // Only the top level is claimed; the caller creates the rest.
        assert!(!images.exists());
        // And it keeps passing once it exists.
        ensure_outside_repo(&images).unwrap();
        ensure_outside_repo(&top).unwrap();
    }

    #[test]
    fn existing_directories_without_the_file_are_refused() {
        let tree = Tree::new("tracked");
        assert!(refused(&tree.root));
        assert!(refused(&tree.root.join("crates")));
        assert!(refused(
            &tree.root.join("crates").join("new").join("deeper")
        ));
        assert!(!tree.root.join("crates").join(IGNORE_FILE).exists());
        assert!(!tree.root.join("crates").join("new").exists());
    }

    #[test]
    fn a_directory_that_ignores_itself_passes_at_any_depth() {
        let tree = Tree::new("ignored");
        let top = tree.ignore("cache", "*\n");
        ensure_outside_repo(&top.join("images")).unwrap();
        let nested = tree.ignore("crates/generated", "# scratch\n\n*\n");
        ensure_outside_repo(&nested.join("a").join("b")).unwrap();
    }

    #[test]
    fn other_patterns_do_not_count() {
        let tree = Tree::new("patterns");
        for (dir, text) in [
            ("a", "*\n!keep\n"),
            ("b", "*.log\n"),
            ("c", ""),
            ("d", "# *\n"),
        ] {
            assert!(refused(&tree.ignore(dir, text).join("x")), "{text:?}");
        }
    }

    #[test]
    fn check_passes_what_would_be_created_without_creating_it() {
        let tree = Tree::new("check");
        let out = tree.root.join("fresh").join("x");
        check_outside_repo(&out).unwrap();
        assert!(!tree.root.join("fresh").exists());
        assert!(check_outside_repo(&tree.root.join("crates")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_an_ignored_directory_into_source_is_refused() {
        let tree = Tree::new("link");
        let cache = tree.ignore("cache", "*\n");
        std::os::unix::fs::symlink(tree.root.join("crates"), cache.join("images")).unwrap();
        assert!(refused(&cache.join("images")));
        assert!(refused(&cache.join("images").join("deeper")));
    }
}
