use crate::error::{Error, Result, corrupt};
use crate::storage::{BRANCH, LEAF, PageId, Pages, u16_at, u32_at};
use std::collections::HashSet;

const MAX: usize = 16;
const MIN: usize = MAX / 2;
const MAX_DEPTH: usize = 32;
pub(crate) const MAX_KEY: usize = 224;

enum Node {
    Leaf {
        keys: Vec<Vec<u8>>,
        next: PageId,
    },
    Branch {
        keys: Vec<Vec<u8>>,
        children: Vec<PageId>,
    },
}

impl Node {
    fn read(pages: &Pages, id: PageId) -> Result<Self> {
        let page = pages.read(id)?;
        let data = &page.data;
        let count = usize::from(u16_at(data, 0)?);
        let link = u32_at(data, 2)?;
        let branch = page.kind == BRANCH;
        if (!branch && page.kind != LEAF) || count > MAX || (branch && (count >= MAX || link == 0))
        {
            return Err(corrupt("invalid index node header"));
        }
        let mut keys = Vec::with_capacity(count);
        let mut children = vec![link];
        let mut pos = 6;
        for _ in 0..count {
            let len = usize::from(u16_at(data, pos)?);
            pos += 2;
            if len == 0 || len > MAX_KEY {
                return Err(corrupt("invalid index key length"));
            }
            let key = data
                .get(pos..pos + len)
                .ok_or_else(|| corrupt("truncated index key"))?;
            if keys
                .last()
                .is_some_and(|last: &Vec<u8>| last.as_slice() >= key)
            {
                return Err(corrupt("unordered index keys"));
            }
            keys.push(key.to_vec());
            pos += len;
            if branch {
                let child = u32_at(data, pos)?;
                if child == 0 {
                    return Err(corrupt("empty index child pointer"));
                }
                children.push(child);
                pos += 4;
            }
        }
        if pos != data.len() {
            return Err(corrupt("trailing index node bytes"));
        }
        Ok(if branch {
            Self::Branch { keys, children }
        } else {
            Self::Leaf { keys, next: link }
        })
    }

    fn write(&self, pages: &mut Pages, id: PageId) -> Result<()> {
        let (kind, keys, link, children) = match self {
            Self::Leaf { keys, next } => (LEAF, keys, *next, [].as_slice()),
            Self::Branch { keys, children } => (BRANCH, keys, children[0], &children[1..]),
        };
        let mut data = (keys.len() as u16).to_le_bytes().to_vec();
        data.extend_from_slice(&link.to_le_bytes());
        for (index, key) in keys.iter().enumerate() {
            data.extend_from_slice(&(key.len() as u16).to_le_bytes());
            data.extend_from_slice(key);
            if kind == BRANCH {
                data.extend_from_slice(&children[index].to_le_bytes());
            }
        }
        pages.put(id, kind, data)
    }

    fn len(&self) -> usize {
        match self {
            Self::Leaf { keys, .. } => keys.len(),
            Self::Branch { children, .. } => children.len(),
        }
    }
}

pub(crate) fn create(pages: &mut Pages) -> Result<PageId> {
    let root = pages.allocate()?;
    Node::Leaf {
        keys: Vec::new(),
        next: 0,
    }
    .write(pages, root)?;
    Ok(root)
}

pub(crate) fn insert(pages: &mut Pages, root: PageId, key: Vec<u8>) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY {
        return Err(Error::Limit("encoded index key bytes"));
    }
    if let Some((separator, right)) = insert_at(pages, root, key, 0)? {
        let left = pages.allocate()?;
        Node::read(pages, root)?.write(pages, left)?;
        Node::Branch {
            keys: vec![separator],
            children: vec![left, right],
        }
        .write(pages, root)?;
    }
    Ok(())
}

fn insert_at(
    pages: &mut Pages,
    id: PageId,
    key: Vec<u8>,
    depth: usize,
) -> Result<Option<(Vec<u8>, PageId)>> {
    if depth >= MAX_DEPTH {
        return Err(corrupt("index depth exceeds limit"));
    }
    let mut node = Node::read(pages, id)?;
    let split = match &mut node {
        Node::Leaf { keys, next } => {
            let index = keys
                .binary_search(&key)
                .err()
                .ok_or_else(|| corrupt("duplicate physical index key"))?;
            keys.insert(index, key);
            if keys.len() <= MAX {
                None
            } else {
                let right = pages.allocate()?;
                let right_keys = keys.split_off(MIN);
                let separator = right_keys[0].clone();
                Node::Leaf {
                    keys: right_keys,
                    next: *next,
                }
                .write(pages, right)?;
                *next = right;
                Some((separator, right))
            }
        }
        Node::Branch { keys, children } => {
            let index = keys.partition_point(|separator| separator <= &key);
            let Some((separator, right)) = insert_at(pages, children[index], key, depth + 1)?
            else {
                return Ok(None);
            };
            keys.insert(index, separator);
            children.insert(index + 1, right);
            if children.len() <= MAX {
                None
            } else {
                let right = pages.allocate()?;
                let right_children = children.split_off(MIN);
                let right_keys = keys.split_off(MIN);
                let separator = keys.pop().unwrap();
                Node::Branch {
                    keys: right_keys,
                    children: right_children,
                }
                .write(pages, right)?;
                Some((separator, right))
            }
        }
    };
    node.write(pages, id)?;
    Ok(split)
}

fn first_key(pages: &Pages, mut id: PageId) -> Result<Vec<u8>> {
    for _ in 0..MAX_DEPTH {
        match Node::read(pages, id)? {
            Node::Leaf { keys, .. } => {
                return keys
                    .into_iter()
                    .next()
                    .ok_or_else(|| corrupt("empty non-root leaf"));
            }
            Node::Branch { children, .. } => id = children[0],
        }
    }
    Err(corrupt("index depth exceeds limit"))
}

fn branch(pages: &Pages, children: Vec<PageId>) -> Result<Node> {
    let keys = children[1..]
        .iter()
        .map(|&id| first_key(pages, id))
        .collect::<Result<_>>()?;
    Ok(Node::Branch { keys, children })
}

pub(crate) fn delete(pages: &mut Pages, root: PageId, key: &[u8]) -> Result<()> {
    delete_at(pages, root, key, 0)?;
    if let Node::Branch { children, .. } = Node::read(pages, root)?
        && children.len() == 1
    {
        Node::read(pages, children[0])?.write(pages, root)?;
        pages.free(children[0])?;
    }
    Ok(())
}

fn delete_at(pages: &mut Pages, id: PageId, key: &[u8], depth: usize) -> Result<bool> {
    if depth >= MAX_DEPTH {
        return Err(corrupt("index depth exceeds limit"));
    }
    let node = match Node::read(pages, id)? {
        Node::Leaf { mut keys, next } => {
            let index = keys
                .binary_search_by(|probe| probe.as_slice().cmp(key))
                .map_err(|_| corrupt("missing physical index key"))?;
            keys.remove(index);
            Node::Leaf { keys, next }
        }
        Node::Branch { keys, mut children } => {
            let index = keys.partition_point(|separator| separator.as_slice() <= key);
            let underfull = delete_at(pages, children[index], key, depth + 1)?;
            if underfull && children.len() > 1 {
                let left = index.saturating_sub(1);
                if merge_or_redistribute(pages, children[left], children[left + 1])? {
                    children.remove(left + 1);
                }
            }
            branch(pages, children)?
        }
    };
    node.write(pages, id)?;
    Ok(node.len() < MIN)
}

fn merge_or_redistribute(pages: &mut Pages, left: PageId, right: PageId) -> Result<bool> {
    let a = Node::read(pages, left)?;
    let b = Node::read(pages, right)?;
    let merged = a.len() + b.len() <= MAX;
    match (a, b) {
        (
            Node::Leaf {
                mut keys,
                next: link,
            },
            Node::Leaf { keys: other, next },
        ) => {
            if link != right {
                return Err(corrupt("sibling leaves are not linked"));
            }
            keys.extend(other);
            if merged {
                Node::Leaf { keys, next }.write(pages, left)?;
            } else {
                let right_keys = keys.split_off(keys.len() / 2);
                Node::Leaf { keys, next: right }.write(pages, left)?;
                Node::Leaf {
                    keys: right_keys,
                    next,
                }
                .write(pages, right)?;
            }
        }
        (
            Node::Branch { mut children, .. },
            Node::Branch {
                children: other, ..
            },
        ) => {
            children.extend(other);
            if merged {
                branch(pages, children)?.write(pages, left)?;
            } else {
                let right_children = children.split_off(children.len() / 2);
                branch(pages, children)?.write(pages, left)?;
                branch(pages, right_children)?.write(pages, right)?;
            }
        }
        _ => return Err(corrupt("index siblings have different kinds")),
    }
    if merged {
        pages.free(right)?;
    }
    Ok(merged)
}

pub(crate) fn visit(
    pages: &Pages,
    root: PageId,
    lower: &[u8],
    upper: Option<&[u8]>,
    mut visitor: impl FnMut(&[u8]) -> Result<bool>,
) -> Result<()> {
    let mut id = root;
    let mut depth = 0;
    let mut budget = pages.high_water()?;
    let mut previous: Option<Vec<u8>> = None;
    let mut in_chain = false;
    while id != 0 && budget != 0 {
        budget -= 1;
        match Node::read(pages, id)? {
            Node::Branch { keys, children } if !in_chain && depth < MAX_DEPTH => {
                id = children[keys.partition_point(|sep| sep.as_slice() <= lower)];
                depth += 1;
            }
            Node::Branch { .. } => return Err(corrupt("invalid index depth or leaf link")),
            Node::Leaf { keys, next } => {
                in_chain = true;
                if let Some(last) = previous.as_ref()
                    && keys.first().is_none_or(|first| last >= first)
                {
                    return Err(corrupt("unordered index leaf chain"));
                }
                for key in &keys[keys.partition_point(|key| key.as_slice() < lower)..] {
                    if upper.is_some_and(|bound| key.as_slice() >= bound) || !visitor(key)? {
                        return Ok(());
                    }
                }
                previous = keys.into_iter().last();
                id = next;
            }
        }
    }
    if id != 0 {
        return Err(corrupt("cyclic index leaf chain"));
    }
    Ok(())
}

type Extent = (Vec<u8>, Vec<u8>, usize);

#[derive(Default)]
struct Validation {
    visited: HashSet<PageId>,
    leaves: Vec<(PageId, PageId)>,
    keys: usize,
}

pub(crate) fn validate(pages: &Pages, root: PageId) -> Result<usize> {
    let mut state = Validation::default();
    validate_at(pages, root, 0, &mut state)?;
    for (index, &(_, next)) in state.leaves.iter().enumerate() {
        if next != state.leaves.get(index + 1).map_or(0, |&(id, _)| id) {
            return Err(corrupt("index leaf chain differs from tree"));
        }
    }
    Ok(state.keys)
}

fn validate_at(pages: &Pages, id: PageId, depth: usize, state: &mut Validation) -> Result<Extent> {
    if depth >= MAX_DEPTH || !state.visited.insert(id) {
        return Err(corrupt("index cycle, shared child, or excessive depth"));
    }
    let node = Node::read(pages, id)?;
    if depth > 0 && node.len() < MIN {
        return Err(corrupt("underfull index node"));
    }
    match node {
        Node::Leaf { mut keys, next } => {
            state.leaves.push((id, next));
            state.keys += keys.len();
            let last = keys.last().cloned().unwrap_or_default();
            let first = if keys.is_empty() {
                Vec::new()
            } else {
                keys.swap_remove(0)
            };
            Ok((first, last, depth))
        }
        Node::Branch { keys, children } => {
            if children.len() < 2 {
                return Err(corrupt("index branch has a single child"));
            }
            let (first, mut last, leaf_depth) = validate_at(pages, children[0], depth + 1, state)?;
            for (separator, child) in keys.into_iter().zip(children[1..].iter().copied()) {
                let (low, high, child_depth) = validate_at(pages, child, depth + 1, state)?;
                if low != separator || last >= low || leaf_depth != child_depth {
                    return Err(corrupt("index child range, separator, or depth mismatch"));
                }
                last = high;
            }
            Ok((first, last, leaf_depth))
        }
    }
}

pub(crate) fn drop_tree(pages: &mut Pages, root: PageId) -> Result<()> {
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        if let Node::Branch { children, .. } = Node::read(pages, id)? {
            pending.extend(children);
        }
        pages.free(id)?;
    }
    Ok(())
}
