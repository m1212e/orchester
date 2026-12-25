//! Evaluates the `compose.rhai` files of a space directory tree into the
//! containers they describe. Only parsing and type checking: nothing is
//! deployed and no secret is resolved.

mod engine;

use rhai::Scope;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use types::{ComposeError, Container, ContainerSpec, SpacePath, is_valid_segment};
use walkdir::WalkDir;

const FILE_NAME: &str = "compose.rhai";

/// Evaluates every `compose.rhai` below `root`. The name of the directory is
/// the root space; each directory below it is a space of its own. Returns
/// the errors of all files if there are any.
pub fn evaluate(root: &Path) -> Result<Vec<Container>, Vec<ComposeError>> {
    let fail = |message: String| {
        vec![ComposeError {
            file: root.to_owned(),
            line: None,
            message,
        }]
    };
    if !root.is_dir() {
        return Err(fail("is not a directory".to_owned()));
    }
    let root_space = root
        .canonicalize()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .and_then(|name| name.parse::<SpacePath>().ok())
        .ok_or_else(|| {
            fail("the directory name is not a valid space name: use a-z, 0-9 and `-`".to_owned())
        })?;

    let files = Rc::new(RefCell::new(engine::FileScope::default()));
    let engine = engine::engine(Rc::clone(&files));
    let walk = WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0 || !entry.file_name().to_string_lossy().starts_with('.')
        });

    let mut containers = Vec::new();
    let mut errors = Vec::new();
    for entry in walk {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                errors.push(ComposeError {
                    file: e.path().unwrap_or(root).to_owned(),
                    line: None,
                    message: e.to_string(),
                });
                continue;
            }
        };
        if !entry.file_type().is_file() || entry.file_name() != FILE_NAME {
            continue;
        }

        let file = entry.path();
        let error = |line: Option<usize>, message: String| ComposeError {
            file: file.to_owned(),
            line,
            message,
        };
        let space = match space_of(root, &root_space, file) {
            Ok(space) => space,
            Err(message) => {
                errors.push(error(None, message));
                continue;
            }
        };

        let scope_of = || -> std::io::Result<engine::FileScope> {
            Ok(engine::FileScope {
                root: root.canonicalize()?,
                dir: file.parent().unwrap_or(root).canonicalize()?,
            })
        };
        match scope_of() {
            Ok(scope) => *files.borrow_mut() = scope,
            Err(e) => {
                errors.push(error(None, e.to_string()));
                continue;
            }
        }

        let mut scope = Scope::new();
        if let Err(mut e) = engine.run_file_with_scope(&mut scope, PathBuf::from(file)) {
            let position = e.take_position();
            errors.push(error(position.line(), e.to_string()));
            continue;
        }

        for (name, _, value) in scope.iter() {
            let Some(spec) = value.try_cast::<ContainerSpec>() else {
                continue;
            };
            let name = name.replace('_', "-");
            if !is_valid_segment(&name) {
                errors.push(error(
                    None,
                    format!("`{name}` is not a valid container name: use a-z, 0-9 and `-`"),
                ));
                continue;
            }
            containers.push(Container {
                space: space.clone(),
                name,
                spec,
            });
        }
    }

    if errors.is_empty() {
        Ok(containers)
    } else {
        Err(errors)
    }
}

/// The space of a file: the root space joined with each directory between
/// the root and the file.
fn space_of(root: &Path, root_space: &SpacePath, file: &Path) -> Result<SpacePath, String> {
    let dir = file.parent().and_then(|dir| dir.strip_prefix(root).ok());
    let mut space = root_space.clone();
    for part in dir.into_iter().flat_map(Path::components) {
        let part = part.as_os_str().to_string_lossy();
        space = space.join(&part).map_err(|_| {
            format!("the directory `{part}` is not a valid space name: use a-z, 0-9 and `-`")
        })?;
    }
    Ok(space)
}

/// Evaluates a `cluster.rhai` (D14.3): every `node(..)` it makes is a
/// section, in the order they were made.
pub fn evaluate_cluster(file: &Path) -> Result<types::ClusterConfig, Vec<ComposeError>> {
    let error = |line: Option<usize>, message: String| {
        vec![ComposeError {
            file: file.to_owned(),
            line,
            message,
        }]
    };
    if !file.is_file() {
        return Err(error(None, "is not a file".to_owned()));
    }
    let sections = std::rc::Rc::default();
    let engine = engine::cluster_engine(std::rc::Rc::clone(&sections));
    let mut scope = Scope::new();
    if let Err(mut e) = engine.run_file_with_scope(&mut scope, PathBuf::from(file)) {
        let position = e.take_position();
        return Err(error(position.line(), e.to_string()));
    }
    drop(engine);
    let nodes = std::rc::Rc::try_unwrap(sections)
        .map(std::cell::RefCell::into_inner)
        .unwrap_or_else(|sections| sections.borrow().clone());
    Ok(types::ClusterConfig { nodes })
}
