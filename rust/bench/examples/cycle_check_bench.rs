//! Benchmarks for cycle-check fast paths (regroup 16k sessions and building 200 UI rows).

use std::time::Duration;

use psychoscript::thread_clock::ThreadClock;
use psychoscript::{Clock, Limits, Runtime};

const BUILD_ROWS: &str = r#"
function rows(n) {
  const out = []
  for (let i = 1; i <= n; i++) out.push({ type: "text", spans: [{ text: "row ", fg: "text.muted" }, { text: String(i), bold: true }] })
  return { type: "show", node: { type: "box", row: false, children: out } }
}
let n = 0; for (let k = 0; k < 50; k++) n += rows(200).node.children.length; return n
"#;

const REGROUP: &str = r#"
function makeSessions(n) {
  const sessions = []
  const now = 1780000000000
  const dirs = ["/home/u/a", "/home/u/b", "/home/u/c", "/home/u/d", "/home/u/e", "/home/u/f", "/home/u/g", "/home/u/h"]
  for (let i = 0; i < n; i++) {
    const t = now - ((i * 7919) % 50000) * 60000
    sessions.push({
      id: "ses_" + i,
      parentID: i > 0 && (i % 5 === 0) ? "ses_" + (i - 1) : undefined,
      projectID: "proj_" + (i & 7),
      title: "Session " + i,
      created: t - 1000,
      updated: t,
      viewed: undefined,
      directory: dirs[i & 7],
    })
  }
  return sessions
}
const NONE = Object.freeze([])
function countNodes(nodes) {
  let total = 0
  for (let i = 0; i < nodes.length; i++) total += 1 + countNodes(nodes[i].children)
  return total
}
function regroup(sessions, mode, children) {
  const ids = new Set()
  for (let i = 0; i < sessions.length; i++) ids.add(sessions[i].id)
  const nodes = new Map()
  for (let i = 0; i < sessions.length; i++) {
    const s = sessions[i]
    nodes.set(s.id, { session: s, children: NONE, time: mode === "created" ? s.created : s.updated, order: i })
  }
  if (children) {
    for (let i = 0; i < sessions.length; i++) {
      const s = sessions[i]
      if (s.parentID && ids.has(s.parentID)) {
        const parent = nodes.get(s.parentID)
        if (parent.children === NONE) parent.children = []
        parent.children.push(nodes.get(s.id))
      }
    }
    for (const node of nodes.values()) {
      if (node.children.length > 1) node.children.sort((a, b) => b.time - a.time)
    }
  }
  const groups = []
  const byKey = new Map()
  for (let i = 0; i < sessions.length; i++) {
    const s = sessions[i]
    if (!s.parentID || !ids.has(s.parentID)) {
      const key = mode === "directory" ? s.directory : s.projectID
      let group = byKey.get(key)
      if (!group) {
        group = { key, roots: [], index: groups.length, label: key, count: 0 }
        byKey.set(key, group)
        groups.push(group)
      }
      group.roots.push(nodes.get(s.id))
    }
  }
  for (let i = 0; i < groups.length; i++) {
    const g = groups[i]
    g.roots.sort((a, b) => b.time - a.time)
    g.count = countNodes(g.roots)
  }
  const latest = new Map()
  for (let i = 0; i < groups.length; i++) {
    const g = groups[i]
    let most = -Infinity
    for (let j = 0; j < g.roots.length; j++) {
      const u = g.roots[j].session.updated
      if (u > most) most = u
    }
    latest.set(g, most)
  }
  groups.sort((a, b) => latest.get(b) - latest.get(a))
  const rows = []
  function walk(group, node, depth, indent, last) {
    const prefix = depth === 0 ? "" : indent + (last ? "└─ " : "├─ ")
    rows.push({ type: "session", session: node.session, group, depth, prefix })
    const inner = depth === 0 ? "" : indent + (last ? "   " : "│  ")
    const ch = node.children
    for (let i = 0; i < ch.length; i++) walk(group, ch[i], depth + 1, inner, i === ch.length - 1)
  }
  for (let i = 0; i < groups.length; i++) {
    const g = groups[i]
    rows.push({ type: "group", group: g, collapsed: false })
    for (let j = 0; j < g.roots.length; j++) walk(g, g.roots[j], 0, "", true)
  }
  return rows.length
}
const sessions = makeSessions(16000); return regroup(sessions, "directory", true)
"#;

fn bench(rt: &Runtime, name: &str, runs: usize, scale: f64, unit: &str, source: &str) {
    let compiled = rt.compile(source).unwrap();
    assert!(rt.execute(&compiled).result.is_ok(), "{name} failed");
    let clk = ThreadClock::current();
    let mut samples: Vec<Duration> = (0..runs)
        .map(|_| {
            let start = clk.now();
            assert!(rt.execute(&compiled).result.is_ok());
            clk.now().saturating_sub(start)
        })
        .collect();
    samples.sort();
    println!(
        "{name:<24} {:>10.2} {unit}",
        samples[runs / 2].as_secs_f64() * scale
    );
}

fn main() {
    let rt = Runtime::make().limits(Limits {
        slice_ms: Some(10_000),
        max_heap_bytes: Some(128 << 20),
        clock: Clock::ThreadCpu,
        ..Limits::default()
    });
    bench(&rt, "regroup-16k", 3, 1e3, "ms", REGROUP);
    bench(
        &rt,
        "build-200-rows",
        7,
        1e6 / 50.0,
        "us/render",
        BUILD_ROWS,
    );
}
