//! In-memory index of a mounted tree.

use std::collections::HashMap;

use crate::client::TreeEntry;
use crate::config::Config;
use crate::error::{ErrorKind, GithubError, GithubResult};
use crate::oid::Oid;

pub(crate) type NodeId = usize;

/// Paths deeper than this cannot be addressed inside a tinysandbox mount,
/// whose sandbox paths hold at most 256 components including the mount name.
const MAX_DEPTH: usize = 255;

/// A file the mount can read.
#[derive(Debug, Clone)]
pub(crate) struct FileInfo {
    /// Mount-relative path without a leading slash.
    pub path: Box<str>,
    pub oid: Oid,
    pub len: u64,
}

pub(crate) enum Node {
    File {
        name: Box<str>,
        index: usize,
    },
    Dir {
        name: Box<str>,
        children: Vec<NodeId>,
        files: std::ops::Range<usize>,
    },
}

impl Node {
    pub fn name(&self) -> &str {
        match self {
            Self::File { name, .. } | Self::Dir { name, .. } => name,
        }
    }
}

/// Result of a path lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    Dir(NodeId),
    File(usize),
}

pub(crate) struct Tree {
    nodes: Vec<Node>,
    /// Files in mount order: depth-first pre-order, children by name.
    files: Vec<FileInfo>,
}

impl Tree {
    pub const ROOT: NodeId = 0;

    pub fn files(&self) -> &[FileInfo] {
        &self.files
    }

    pub fn file_range(&self, found: Found) -> std::ops::Range<usize> {
        match found {
            Found::File(i) => i..i + 1,
            Found::Dir(id) => match &self.nodes[id] {
                Node::Dir { files, .. } => files.clone(),
                Node::File { .. } => unreachable!("directory id"),
            },
        }
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id]
    }

    pub fn lookup(&self, components: &[&str]) -> GithubResult<Found> {
        let mut current = Self::ROOT;
        for (depth, component) in components.iter().enumerate() {
            let Node::Dir { children, .. } = &self.nodes[current] else {
                unreachable!("lookup only descends through directories")
            };
            let found = children
                .binary_search_by(|child| self.nodes[*child].name().cmp(component))
                .map_err(|_| not_found(components))?;
            let child = children[found];
            match &self.nodes[child] {
                Node::Dir { .. } => current = child,
                Node::File { index, .. } => {
                    if depth + 1 == components.len() {
                        return Ok(Found::File(*index));
                    }
                    return Err(GithubError::new(
                        ErrorKind::NotADirectory,
                        format!("{} is a file", components[..=depth].join("/")),
                    ));
                }
            }
        }
        Ok(Found::Dir(current))
    }

    pub fn children(&self, dir: NodeId) -> &[NodeId] {
        match &self.nodes[dir] {
            Node::Dir { children, .. } => children,
            Node::File { .. } => &[],
        }
    }
}

fn not_found(components: &[&str]) -> GithubError {
    GithubError::new(
        ErrorKind::NotFound,
        format!("/{} not found", components.join("/")),
    )
}

enum Building {
    File { name: Box<str>, oid: Oid, len: u64 },
    Dir { name: Box<str>, children: Vec<NodeId> },
}

pub(crate) struct TreeBuilder {
    nodes: Vec<Building>,
    dirs: HashMap<String, NodeId>,
    files: HashMap<String, NodeId>,
}

impl TreeBuilder {
    pub fn new() -> Self {
        let mut dirs = HashMap::new();
        dirs.insert(String::new(), 0);
        Self {
            nodes: vec![Building::Dir {
                name: "".into(),
                children: Vec::new(),
            }],
            dirs,
            files: HashMap::new(),
        }
    }

    /// Adds one listing entry; `prefix` is the listed tree's mount-relative
    /// path with a trailing slash, or empty for the root.
    pub fn add(&mut self, config: &Config, prefix: &str, entry: &TreeEntry, flat: bool) -> bool {
        let path = format!("{prefix}{}", entry.path);
        let components: Vec<&str> = path.split('/').collect();
        let skip = |reason: &str| {
            config.report(&GithubError::new(
                ErrorKind::UnsupportedEntry,
                format!("skipped {path:?}: {reason}"),
            ));
            false
        };
        if flat && entry.path.contains('/') {
            return skip("invalid flat name");
        }
        if components
            .iter()
            .any(|c| c.is_empty() || *c == "." || *c == ".." || c.contains('\0'))
        {
            return skip("the name cannot be a sandbox path component");
        }
        if components.len() > MAX_DEPTH {
            return skip("the path is too deep");
        }
        let is_file = match (entry.kind.as_str(), entry.mode.as_str()) {
            ("blob", "100644" | "100755" | "120000") => true,
            ("tree", "040000" | "40000") | ("commit", "160000") => false,
            (kind, mode) => return skip(&format!("unsupported entry type {kind} {mode}")),
        };
        let (parent_path, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
        let Some(parent) = self.ensure_dir(parent_path) else {
            return skip("a parent path is a file");
        };
        if is_file {
            let oid = entry.sha;
            let len = entry.size.expect("validated blob");
            if self.dirs.contains_key(&path) || self.files.contains_key(&path) {
                return false;
            }
            let id = self.push(Building::File {
                name: name.into(),
                oid,
                len,
            });
            self.attach(parent, id);
            self.files.insert(path, id);
        } else if self.ensure_dir(&path).is_none() {
            return skip("a file has the same path");
        }
        entry.kind == "tree"
    }

    fn push(&mut self, node: Building) -> NodeId {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn attach(&mut self, parent: NodeId, child: NodeId) {
        if let Building::Dir { children, .. } = &mut self.nodes[parent] {
            children.push(child);
        }
    }

    fn ensure_dir(&mut self, path: &str) -> Option<NodeId> {
        if let Some(id) = self.dirs.get(path) {
            return Some(*id);
        }
        if self.files.contains_key(path) {
            return None;
        }
        let (parent_path, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = self.ensure_dir(parent_path)?;
        let id = self.push(Building::Dir {
            name: name.into(),
            children: Vec::new(),
        });
        self.attach(parent, id);
        self.dirs.insert(path.to_owned(), id);
        Some(id)
    }

    pub fn finish(self) -> Tree {
        let mut nodes: Vec<Option<Building>> = self.nodes.into_iter().map(Some).collect();
        let mut out = Vec::with_capacity(nodes.len());
        let mut files = Vec::new();
        // Depth-first pre-order over sorted children assigns final ids and
        // mount order together.
        fn visit(
            id: NodeId,
            prefix: &str,
            nodes: &mut [Option<Building>],
            out: &mut Vec<Node>,
            files: &mut Vec<FileInfo>,
        ) -> NodeId {
            let node = nodes[id].take().expect("each node is visited once");
            let slot = out.len();
            match node {
                Building::File { name, oid, len } => {
                    files.push(FileInfo {
                        path: format!("{prefix}{name}").into(),
                        oid,
                        len,
                    });
                    out.push(Node::File {
                        name,
                        index: files.len() - 1,
                    });
                }
                Building::Dir { name, mut children } => {
                    out.push(Node::Dir {
                        name: name.clone(),
                        files: files.len()..files.len(),
                        children: Vec::new(),
                    });
                    children.sort_by(|a, b| node_name(nodes, *a).cmp(node_name(nodes, *b)));
                    let child_prefix = if slot == 0 {
                        String::new()
                    } else {
                        format!("{prefix}{name}/")
                    };
                    let ids: Vec<NodeId> = children
                        .into_iter()
                        .map(|child| visit(child, &child_prefix, nodes, out, files))
                        .collect();
                    if let Node::Dir {
                        children,
                        files: span,
                        ..
                    } = &mut out[slot]
                    {
                        span.end = files.len();
                        *children = ids;
                    }
                }
            }
            slot
        }
        fn node_name(nodes: &[Option<Building>], id: NodeId) -> &str {
            match nodes[id].as_ref().expect("children are unvisited") {
                Building::File { name, .. } | Building::Dir { name, .. } => name,
            }
        }
        visit(0, "", &mut nodes, &mut out, &mut files);
        Tree { nodes: out, files }
    }
}
