//! Tree edit distance between counterexamples, for judging shrinkers.
//!
//! A counterexample is an s-expression in the workload's case format, e.g.
//! `((T (E) 0 0 (E)) 1 0 0)`. Haskell's `show` also separates tuple fields
//! with commas, `((T (E) 0 0 (E)),1,0,0)`, so commas count as whitespace.
//! Each parenthesized list becomes an interior node labelled `*` whose
//! children are its elements, and each atom becomes a leaf labelled with its
//! text. The distance is the Zhang–Shasha tree edit distance with unit costs
//! (insert, delete, relabel), as computed by the `zss` Python package
//! (`simple_distance`) in the "Evaluating Shrinking" artifact. The parsing
//! and sizes follow that artifact's scripts too, so numbers are comparable.

/// An ordered, labelled tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tree {
    pub(crate) label: String,
    pub(crate) children: Vec<Tree>,
}

fn tokenize(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '(' | ')' => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                tokens.push(c.to_string());
            }
            ',' | ' ' | '\t' | '\n' | '\r' => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn parse(tokens: &[String], i: usize) -> (Option<Tree>, usize) {
    match tokens.get(i).map(String::as_str) {
        None => (None, i),
        Some(")") => (None, i),
        Some("(") => {
            let mut node = Tree {
                label: "*".into(),
                children: vec![],
            };
            let mut j = i + 1;
            while j < tokens.len() && tokens[j] != ")" {
                let (child, next) = parse(tokens, j);
                if let Some(child) = child {
                    node.children.push(child);
                }
                // A stray ')' would otherwise stall the loop.
                j = if next == j { j + 1 } else { next };
            }
            (Some(node), j + 1)
        }
        Some(atom) => (
            Some(Tree {
                label: atom.to_string(),
                children: vec![],
            }),
            i + 1,
        ),
    }
}

/// Parse a counterexample. Several top-level atoms (no enclosing parens)
/// become the children of a `ROOT` node. `None` for an empty string.
pub(crate) fn parse_counterexample(s: &str) -> Option<Tree> {
    let tokens = tokenize(s);
    if tokens.is_empty() {
        return None;
    }
    if tokens[0] != "(" {
        return Some(Tree {
            label: "ROOT".into(),
            children: tokens
                .into_iter()
                .map(|t| Tree {
                    label: t,
                    children: vec![],
                })
                .collect(),
        });
    }
    parse(&tokens, 0).0
}

/// A counterexample's size: its atoms and lists (every token but `)`).
pub(crate) fn size(s: &str) -> usize {
    tokenize(s).iter().filter(|t| *t != ")").count()
}

/// Post-order nodes, with each node's leftmost-leaf index and the keyroots.
struct Annotated<'a> {
    labels: Vec<&'a str>,
    lmd: Vec<usize>,
    keyroots: Vec<usize>,
}

fn annotate(t: &Tree) -> Annotated<'_> {
    fn walk<'a>(t: &'a Tree, labels: &mut Vec<&'a str>, lmd: &mut Vec<usize>) -> usize {
        let mut first_leaf = None;
        for c in &t.children {
            let l = walk(c, labels, lmd);
            first_leaf.get_or_insert(l);
        }
        let idx = labels.len();
        labels.push(&t.label);
        let l = first_leaf.unwrap_or(idx);
        lmd.push(l);
        l
    }
    let (mut labels, mut lmd) = (Vec::new(), Vec::new());
    walk(t, &mut labels, &mut lmd);
    // A keyroot is the highest node with a given leftmost leaf.
    let mut keyroots = Vec::new();
    for i in 0..labels.len() {
        if !(i + 1..labels.len()).any(|j| lmd[j] == lmd[i]) {
            keyroots.push(i);
        }
    }
    Annotated {
        labels,
        lmd,
        keyroots,
    }
}

/// Zhang–Shasha tree edit distance with unit insert, delete and relabel costs.
pub(crate) fn tree_edit_distance(a: &Tree, b: &Tree) -> usize {
    let (a, b) = (annotate(a), annotate(b));
    let (n, m) = (a.labels.len(), b.labels.len());
    let mut td = vec![vec![0usize; m]; n];
    for &i in &a.keyroots {
        for &j in &b.keyroots {
            let (li, lj) = (a.lmd[i], b.lmd[j]);
            let (rows, cols) = (i - li + 2, j - lj + 2);
            let mut fd = vec![vec![0usize; cols]; rows];
            for x in 1..rows {
                fd[x][0] = fd[x - 1][0] + 1;
            }
            for y in 1..cols {
                fd[0][y] = fd[0][y - 1] + 1;
            }
            for x in 1..rows {
                for y in 1..cols {
                    let (ai, bj) = (li + x - 1, lj + y - 1);
                    let delete = fd[x - 1][y] + 1;
                    let insert = fd[x][y - 1] + 1;
                    if a.lmd[ai] == li && b.lmd[bj] == lj {
                        let relabel = fd[x - 1][y - 1] + usize::from(a.labels[ai] != b.labels[bj]);
                        fd[x][y] = delete.min(insert).min(relabel);
                        td[ai][bj] = fd[x][y];
                    } else {
                        let p = a.lmd[ai] - li;
                        let q = b.lmd[bj] - lj;
                        fd[x][y] = delete.min(insert).min(fd[p][q] + td[ai][bj]);
                    }
                }
            }
        }
    }
    td[n - 1][m - 1]
}

/// The distance between two counterexamples, or `None` if either is empty.
pub(crate) fn distance(a: &str, b: &str) -> Option<usize> {
    Some(tree_edit_distance(
        &parse_counterexample(a)?,
        &parse_counterexample(b)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_and_relabelled() {
        assert_eq!(distance("(T (E) 0 0 (E))", "(T (E) 0 0 (E))"), Some(0));
        assert_eq!(distance("(T (E) 0 0 (E))", "(T (E) 1 0 (E))"), Some(1));
        assert_eq!(
            distance("((T (E) 0 0 (E)),1,0,0)", "((T (E) 0 0 (E)) 1 0 0)"),
            Some(0)
        );
    }

    #[test]
    fn insertions_and_deletions() {
        // Delete one leaf.
        assert_eq!(distance("(a b c)", "(a c)"), Some(1));
        // Replace a subtree `(E)` (one list node, one leaf) by the atom `x`:
        // relabel the list node and delete its leaf.
        assert_eq!(distance("(a (E))", "(a x)"), Some(2));
        // Empty strings have no distance.
        assert_eq!(distance("", "(a)"), None);
    }

    /// The Zhang–Shasha paper's example: f(d(a c(b)) e) vs f(c(d(a b)) e)
    /// has distance 2.
    #[test]
    fn zhang_shasha_reference_example() {
        let leaf = |l: &str| Tree {
            label: l.into(),
            children: vec![],
        };
        let node = |l: &str, c: Vec<Tree>| Tree {
            label: l.into(),
            children: c,
        };
        let a = node(
            "f",
            vec![
                node("d", vec![leaf("a"), node("c", vec![leaf("b")])]),
                leaf("e"),
            ],
        );
        let b = node(
            "f",
            vec![
                node("c", vec![node("d", vec![leaf("a"), leaf("b")])]),
                leaf("e"),
            ],
        );
        assert_eq!(tree_edit_distance(&a, &b), 2);
    }

    #[test]
    fn sizes_count_atoms_and_lists() {
        assert_eq!(size("((T (E) 0 0 (E)),1,0,0)"), 12);
        assert_eq!(size("E"), 1);
        assert_eq!(size(""), 0);
    }
}
