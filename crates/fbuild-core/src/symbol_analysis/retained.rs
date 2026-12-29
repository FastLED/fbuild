//! Retained-size analysis: what disappears when one symbol goes away (#2676).
//!
//! The bloat report can say how many bytes a symbol occupies, but not what the
//! image saves when it is removed — a shared helper keeps its bytes alive
//! through every remaining caller. This module answers the removal question with
//! an immediate-dominator tree over the typed, address-qualified reference graph
//! ([`super::ReferenceAnalysis::edges`]): a symbol's *retained* bytes are the
//! exclusive bytes of every reachable symbol it dominates, i.e. exactly the
//! bytes that disappear with it.
//!
//! Reachability is measured from the confirmed retention roots, and the share of
//! sized bytes the graph explains is reported as a confidence figure, so a low
//! coverage graph is never mistaken for a precise answer. Two properties hold by
//! construction and are asserted by the tests:
//!
//! * a symbol's retained bytes are never below its own size, and never above
//!   the reachable bytes,
//! * the retained bytes of the root set plus the bytes shared between two or
//!   more roots sum to the reachable bytes — every reachable node descends from
//!   the virtual entry, whose own retained bytes are exactly that shared part.
//!
//! Nodes are addresses, not names: two names for one address are one symbol, and
//! an alias never invents retained bytes. Self edges are ignored — a jump to
//! oneself cannot dominate anything new.
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::{FineGrainedSymbol, FineGrainedSymbolMap};

const UNVISITED: usize = usize::MAX;

/// One reachable symbol and the bytes that disappear with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetainedSymbol {
    pub name: String,
    pub address: u64,
    pub size: u64,
    pub retained: u64,
    pub archive: Option<String>,
    pub object: Option<String>,
}

/// Byte roll-up over one archive or one object file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetainedGroup {
    pub label: String,
    pub symbols: usize,
    pub bytes: u64,
}

/// A strongly connected component: bytes that cannot be removed piecewise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetainedCycle {
    pub members: Vec<String>,
    pub count: usize,
    pub bytes: u64,
}

/// The complete retained-size view of one binary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RetainedReport {
    /// Confirmed retention roots the reachability walk starts from.
    pub roots: Vec<String>,
    /// Distinct reference edges (source → target) that contributed.
    pub edges: usize,
    /// Symbols that appear as an edge endpoint or a root.
    pub nodes: usize,
    pub reachable_nodes: usize,
    /// Sum of every sized symbol's own bytes, aliases counted once.
    pub sized_bytes: u64,
    pub reachable_bytes: u64,
    /// Reachable bytes that two or more roots keep alive, so no single root
    /// frees them (`retained(roots) + shared_bytes == reachable_bytes`).
    pub shared_bytes: u64,
    pub unreachable_bytes: u64,
    pub unreachable_symbols: usize,
    /// Highest retained bytes first, `top` rows.
    pub top: Vec<RetainedSymbol>,
    /// Retained bytes of each confirmed root, highest first.
    pub top_roots: Vec<RetainedSymbol>,
    pub archives: Vec<RetainedGroup>,
    pub objects: Vec<RetainedGroup>,
    pub cycles: Vec<RetainedCycle>,
    /// Largest unreachable-from-any-root symbols, `top` rows.
    pub unreachable: Vec<RetainedSymbol>,
    pub limitations: Vec<String>,
}

impl RetainedReport {
    /// Share of sized bytes reachable from a root, `0.0` on an empty map.
    #[must_use]
    pub fn reachable_share(&self) -> f64 {
        if self.sized_bytes == 0 {
            return 0.0;
        }
        self.reachable_bytes as f64 / self.sized_bytes as f64
    }

    /// Human-readable block for `fbuild bloat retained`.
    #[must_use]
    pub fn text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(
            out,
            "retained-size analysis: {} of {} sized bytes reachable from {} root(s) ({:.1}% confidence)",
            self.reachable_bytes,
            self.sized_bytes,
            self.roots.len(),
            self.reachable_share() * 100.0
        );
        let _ = writeln!(
            out,
            "  graph: {} nodes, {} reachable, {} edges",
            self.nodes, self.reachable_nodes, self.edges
        );
        if !self.roots.is_empty() {
            let _ = writeln!(out, "  roots: {}", self.roots.join(", "));
            let _ = writeln!(out, "  shared between roots: {} B", self.shared_bytes);
        }
        if !self.top.is_empty() {
            let _ = writeln!(
                out,
                "\nretained bytes (removing the symbol frees all of it):"
            );
            let _ = writeln!(out, "  {:>9}  {:>7}  symbol", "retained", "size");
            for row in &self.top {
                let _ = writeln!(
                    out,
                    "  {:>9}  {:>7}  {}  [{}]",
                    row.retained,
                    row.size,
                    row.name,
                    group_label(row.archive.as_deref(), row.object.as_deref())
                );
            }
        }
        if !self.top_roots.is_empty() {
            let _ = writeln!(out, "\ntop roots by retained bytes:");
            for row in &self.top_roots {
                let _ = writeln!(out, "  {:>9}  {}", row.retained, row.name);
            }
        }
        if !self.archives.is_empty() {
            let _ = writeln!(out, "\nper-archive reachable bytes:");
            for group in &self.archives {
                let _ = writeln!(
                    out,
                    "  {:>9}  {} symbol(s)  {}",
                    group.bytes, group.symbols, group.label
                );
            }
        }
        if !self.objects.is_empty() {
            let _ = writeln!(out, "\nper-object reachable bytes:");
            for group in &self.objects {
                let _ = writeln!(
                    out,
                    "  {:>9}  {} symbol(s)  {}",
                    group.bytes, group.symbols, group.label
                );
            }
        }
        if !self.cycles.is_empty() {
            let _ = writeln!(out, "\ncycles (cannot be removed piecewise):");
            for cycle in &self.cycles {
                let _ = writeln!(
                    out,
                    "  {:>9}  {}  {}",
                    cycle.bytes,
                    cycle.count,
                    cycle.members.join(" → ")
                );
            }
        }
        let _ = writeln!(
            out,
            "\nunreachable from any root: {} B across {} symbol(s)",
            self.unreachable_bytes, self.unreachable_symbols
        );
        for row in &self.unreachable {
            let _ = writeln!(out, "  {:>9}  {}", row.size, row.name);
        }
        if !self.limitations.is_empty() {
            let _ = writeln!(out, "\nlimitations:");
            for line in &self.limitations {
                let _ = writeln!(out, "  {line}");
            }
        }
        out
    }
}

fn group_label(archive: Option<&str>, object: Option<&str>) -> String {
    match (archive, object) {
        (Some(a), Some(o)) => format!("{a}({o})"),
        (Some(a), None) => a.to_string(),
        (None, Some(o)) => o.to_string(),
        (None, None) => "(unattributed)".into(),
    }
}

#[derive(Debug, Clone, Default)]
struct Label {
    name: String,
    archive: Option<String>,
    object: Option<String>,
    /// Upper-case `nm` letter: a global binding, preferred as the name.
    strong: bool,
}

/// Preferred row per symbol: global binding, then the shortest name, then the
/// lexicographically first.
/// shortest name, then the lexicographically first.
fn prefer(candidate: &FineGrainedSymbol, current: &Label) -> bool {
    let strong = candidate.sym_type.is_ascii_uppercase();
    if strong != current.strong {
        return strong;
    }
    let len = candidate.demangled.len();
    if len != current.name.len() {
        return len < current.name.len();
    }
    candidate.demangled < current.name
}

/// Address-keyed graph plus a virtual entry node (index `addresses.len()`)
/// whose successors are the confirmed roots.
#[derive(Debug, Clone, Default)]
struct Graph {
    addresses: Vec<u64>,
    index: BTreeMap<u64, usize>,
    sizes: Vec<u64>,
    labels: Vec<Label>,
    succ: Vec<Vec<usize>>,
}

impl Graph {
    fn node(&mut self, address: u64) -> usize {
        if let Some(id) = self.index.get(&address) {
            return *id;
        }
        let id = self.addresses.len();
        self.addresses.push(address);
        self.index.insert(address, id);
        self.sizes.push(0);
        self.labels.push(Label::default());
        self.succ.push(Vec::new());
        id
    }

    fn entry(&self) -> usize {
        self.addresses.len()
    }
}

fn build_graph(map: &FineGrainedSymbolMap) -> Graph {
    let mut graph = Graph::default();
    for symbol in &map.symbols {
        let id = graph.node(symbol.address);
        if symbol.size > graph.sizes[id] {
            graph.sizes[id] = symbol.size;
        }
        let label = &mut graph.labels[id];
        if label.name.is_empty() || prefer(symbol, label) {
            *label = Label {
                name: symbol.demangled.clone(),
                archive: symbol.archive.clone(),
                object: symbol.object.clone(),
                strong: symbol.sym_type.is_ascii_uppercase(),
            };
        }
    }
    let mut seen = BTreeSet::new();
    for edge in &map.reference_analysis.edges {
        let from = graph.node(edge.source.address);
        let to = graph.node(edge.target.address);
        if from == to || !seen.insert((from, to)) {
            continue;
        }
        graph.succ[from].push(to);
    }
    let mut roots = Vec::new();
    for root in &map.reference_analysis.roots {
        let id = graph.node(root.symbol.address);
        if graph.labels[id].name.is_empty() {
            graph.labels[id].name = root.symbol.name.clone();
        }
        roots.push(id);
    }
    roots.sort_unstable();
    roots.dedup();
    graph.succ.push(roots);
    graph
}

/// Iterative DFS from `entry`; `dfnum[node] == UNVISITED` means unreachable.
fn depth_first(succ: &[Vec<usize>], entry: usize) -> Vec<usize> {
    let mut dfnum = vec![UNVISITED; succ.len()];
    let mut counter = 0usize;
    dfnum[entry] = counter;
    counter += 1;
    let mut stack = vec![(entry, 0usize)];
    while let Some((node, child)) = stack.pop() {
        let children: &[usize] = &succ[node];
        if child < children.len() {
            stack.push((node, child + 1));
            let next = children[child];
            if dfnum[next] == UNVISITED {
                dfnum[next] = counter;
                counter += 1;
                stack.push((next, 0));
            }
        }
    }
    dfnum
}

fn intersect(a: usize, b: usize, idom: &[usize], dfnum: &[usize]) -> usize {
    let mut a = a;
    let mut b = b;
    while a != b {
        while dfnum[a] > dfnum[b] {
            a = idom[a];
        }
        while dfnum[b] > dfnum[a] {
            b = idom[b];
        }
    }
    a
}

/// Cooper-Harvey-Kennedy immediate dominators over the reachable subgraph.
fn immediate_dominators(
    succ: &[Vec<usize>],
    entry: usize,
    dfnum: &[usize],
) -> (Vec<usize>, Vec<usize>) {
    let n = succ.len();
    let mut preds = vec![Vec::new(); n];
    for (from, edges) in succ.iter().enumerate() {
        for &to in edges {
            preds[to].push(from);
        }
    }
    let mut order: Vec<usize> = (0..n).filter(|v| dfnum[*v] != UNVISITED).collect();
    order.sort_by_key(|v| dfnum[*v]);
    let mut idom = vec![UNVISITED; n];
    idom[entry] = entry;
    let budget = n.saturating_mul(2).saturating_add(4);
    for _ in 0..budget {
        let mut changed = false;
        for &node in order.iter().rev() {
            if node == entry {
                continue;
            }
            let mut new = UNVISITED;
            for &pred in &preds[node] {
                if dfnum[pred] == UNVISITED || idom[pred] == UNVISITED {
                    continue;
                }
                new = if new == UNVISITED {
                    pred
                } else {
                    intersect(pred, new, &idom, dfnum)
                };
            }
            if new != UNVISITED && idom[node] != new {
                idom[node] = new;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    (idom, order)
}

/// Kosaraju strongly connected components over the reachable subgraph.
fn strongly_connected(succ: &[Vec<usize>], entry: usize, dfnum: &[usize]) -> Vec<Vec<usize>> {
    let n = succ.len();
    let mut seen = vec![false; n];
    let mut finish = Vec::new();
    seen[entry] = true;
    let mut stack = vec![(entry, 0usize)];
    while let Some((node, child)) = stack.pop() {
        let children: &[usize] = &succ[node];
        if child < children.len() {
            stack.push((node, child + 1));
            let next = children[child];
            if !seen[next] {
                seen[next] = true;
                stack.push((next, 0));
            }
        } else {
            finish.push(node);
        }
    }
    let mut preds = vec![Vec::new(); n];
    for (from, edges) in succ.iter().enumerate() {
        if dfnum[from] == UNVISITED {
            continue;
        }
        for &to in edges {
            preds[to].push(from);
        }
    }
    let mut assigned = vec![false; n];
    let mut components = Vec::new();
    for &node in finish.iter().rev() {
        if assigned[node] {
            continue;
        }
        let mut members = Vec::new();
        assigned[node] = true;
        let mut walk = vec![node];
        while let Some(current) = walk.pop() {
            members.push(current);
            for &pred in &preds[current] {
                if !assigned[pred] && dfnum[pred] != UNVISITED {
                    assigned[pred] = true;
                    walk.push(pred);
                }
            }
        }
        components.push(members);
    }
    components
}

/// Build the report row for one address.
fn row(graph: &Graph, id: usize, retained: &[u64], bytes: u64) -> RetainedSymbol {
    RetainedSymbol {
        name: if graph.labels[id].name.is_empty() {
            format!("0x{:x}", graph.addresses[id])
        } else {
            graph.labels[id].name.clone()
        },
        address: graph.addresses[id],
        size: bytes,
        retained: retained[id],
        archive: graph.labels[id].archive.clone(),
        object: graph.labels[id].object.clone(),
    }
}

fn object_key(row: &RetainedSymbol) -> Option<String> {
    row.object.as_deref().map(|o| match row.archive.as_deref() {
        Some(archive) => format!("{archive}({o})"),
        None => o.to_string(),
    })
}

/// Compute the retained-size view over one symbol map.
#[must_use]
pub fn analyze(map: &FineGrainedSymbolMap, top: usize) -> RetainedReport {
    let graph = build_graph(map);
    let entry = graph.entry();
    let dfnum = depth_first(&graph.succ, entry);
    let (idom, order) = immediate_dominators(&graph.succ, entry, &dfnum);
    let mut retained = graph.sizes.clone();
    retained.resize(entry + 1, 0);
    for &node in order.iter().rev() {
        if node == entry {
            continue;
        }
        let parent = idom[node];
        if parent != UNVISITED && parent != node {
            retained[parent] += retained[node];
        }
    }
    let reachable: Vec<bool> = dfnum.iter().map(|d| *d != UNVISITED).collect();
    let rows: Vec<RetainedSymbol> = (0..graph.addresses.len())
        .filter(|id| reachable[*id])
        .map(|id| row(&graph, id, &retained, graph.sizes[id]))
        .collect();
    let root_ids: Vec<usize> = graph.succ[entry].clone();
    let top_roots: Vec<RetainedSymbol> = root_ids
        .iter()
        .map(|id| row(&graph, *id, &retained, graph.sizes[*id]))
        .collect();
    let unreachable_rows: Vec<RetainedSymbol> = (0..graph.addresses.len())
        .filter(|id| !reachable[*id] && graph.sizes[*id] > 0)
        .map(|id| row(&graph, id, &graph.sizes, graph.sizes[id]))
        .collect();
    let components = strongly_connected(&graph.succ, entry, &dfnum);
    let sized_bytes: u64 = graph.sizes.iter().sum();
    let reachable_bytes: u64 = rows.iter().map(|r| r.size).sum();
    let roots: Vec<String> = top_roots.iter().map(|r| r.name.clone()).collect();
    let root_retained: u64 = top_roots.iter().map(|r| r.retained).sum();
    RetainedReport {
        roots,
        edges: graph.succ.iter().take(entry).map(Vec::len).sum(),
        nodes: entry,
        reachable_nodes: rows.len(),
        sized_bytes,
        reachable_bytes,
        shared_bytes: reachable_bytes.saturating_sub(root_retained),
        unreachable_bytes: unreachable_rows.iter().map(|r| r.size).sum(),
        unreachable_symbols: unreachable_rows.len(),
        top: ranked(rows.clone(), top),
        top_roots: ranked(top_roots, top),
        archives: group_rows(&rows, |r| r.archive.as_deref().map(String::from)),
        objects: group_rows(&rows, object_key),
        cycles: cycles(&components, &graph, top),
        unreachable: ranked(unreachable_rows, top),
        limitations: limitations(&graph, &dfnum, sized_bytes, reachable_bytes),
    }
}

fn ranked(rows: Vec<RetainedSymbol>, top: usize) -> Vec<RetainedSymbol> {
    let mut rows = rows;
    rows.sort_by(|a, b| {
        b.retained
            .cmp(&a.retained)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.address.cmp(&b.address))
    });
    if top > 0 {
        rows.truncate(top);
    }
    rows
}

fn group_rows(
    rows: &[RetainedSymbol],
    key: fn(&RetainedSymbol) -> Option<String>,
) -> Vec<RetainedGroup> {
    let mut grouped = BTreeMap::<String, (usize, u64)>::new();
    for row in rows {
        let Some(label) = key(row) else {
            continue;
        };
        let slot = grouped.entry(label).or_insert((0, 0));
        slot.0 += 1;
        slot.1 += row.size;
    }
    let mut groups: Vec<RetainedGroup> = grouped
        .into_iter()
        .map(|(label, (symbols, bytes))| RetainedGroup {
            label,
            symbols,
            bytes,
        })
        .collect();
    groups.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.label.cmp(&b.label)));
    groups.truncate(10);
    groups
}

fn cycles(components: &[Vec<usize>], graph: &Graph, top: usize) -> Vec<RetainedCycle> {
    let mut cycles = Vec::new();
    for members in components {
        let real: Vec<usize> = members
            .iter()
            .copied()
            .filter(|id| *id < graph.addresses.len())
            .collect();
        let self_edge = real.len() == 1 && graph.succ[real[0]].contains(&real[0]);
        if real.len() < 2 && !self_edge {
            continue;
        }
        let mut names: Vec<String> = real
            .iter()
            .map(|id| {
                if graph.labels[*id].name.is_empty() {
                    format!("0x{:x}", graph.addresses[*id])
                } else {
                    graph.labels[*id].name.clone()
                }
            })
            .collect();
        names.sort();
        let bytes = real.iter().map(|id| graph.sizes[*id]).sum();
        cycles.push(RetainedCycle {
            members: names,
            count: real.len(),
            bytes,
        });
    }
    cycles.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.members.cmp(&b.members))
    });
    if top > 0 {
        cycles.truncate(top);
    }
    cycles
}

fn limitations(
    graph: &Graph,
    dfnum: &[usize],
    sized_bytes: u64,
    reachable_bytes: u64,
) -> Vec<String> {
    let mut out = Vec::new();
    if graph.succ[graph.entry()].is_empty() {
        out.push(
            "no confirmed retention roots: no reachability walk ran, every symbol is in the unreachable bucket"
                .to_string(),
        );
    }
    let analysed = dfnum.iter().filter(|d| **d != UNVISITED).count();
    if analysed <= 1 && sized_bytes > 0 {
        out.push(
            "the reference graph carries no edge out of a root: retained bytes equal the roots' own bytes"
                .to_string(),
        );
    }
    if sized_bytes > 0 && reachable_bytes < sized_bytes {
        out.push(format!(
            "{} of {} sized bytes are outside the reachable graph; runtime-only dispatch, unresolved targets and literal-pool edges are partial",
            sized_bytes - reachable_bytes,
            sized_bytes
        ));
    }
    out
}
