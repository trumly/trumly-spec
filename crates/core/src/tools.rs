//! The read side of the agent tools, as pure functions over a checked project. The local MCP server, the hosted
//! one and the browser all call these, so the same question gets the same answer everywhere.
//!
//! What stays with the host: the revision and path of a file (they depend on where the files live), `status`
//! (it depends on git or on the cloud's last sync), and actually writing changes.

use serde_json::{Value, json};

use crate::model::Node;
use crate::ops::rename_node;
use crate::report::{Report, findings_list, node_to_json, result_json};
use crate::rules::Status;
use crate::structure::Finding;
use crate::vocab;

/// Run the tool `name` over `report`. `None` means this module has no such tool, so the host may offer its own.
///
/// Besides the agent-facing tools there are two the hosts use to build their write tools:
/// `_standing` (how the project stands after a change, with the findings about `id`) and
/// `_rename_edit` (what renaming `from` to `to` would write and delete, as nodes) and
/// `_prepare` (a node about to be written: the node with what the vocabulary knows filled in, what was, and advice).
/// `get_index` takes a host-set `_write` flag, so a read-only agent is not asked to write an overview.
pub fn call(report: &Report, name: &str, args: &Value) -> Option<Result<Value, String>> {
    Some(match name {
        "check" => Ok(check_summary(report, args)),
        "get_index" => Ok(json!(vocab::agent_index(report, args["_write"].as_bool().unwrap_or(false)))),
        "describe_types" => Ok(vocab::describe_types(report, args)),
        "_prepare" => Ok(vocab::prepare(report, &args["node"], args["is_new"].as_bool().unwrap_or(true))),
        "get_node" => get_node(report, args),
        "list_nodes" => Ok(list_nodes(report, args)),
        "search" => search(report, args),
        "get_links" => get_links(report, args),
        "_standing" => Ok(standing(report, args["id"].as_str())),
        "_rename_edit" => rename_edit(report, args),
        _ => return None,
    })
}

fn failed_rules(report: &Report) -> Vec<Value> {
    report.evaluation.results.iter().filter(|r| r.status == Status::Fail).map(result_json).collect()
}

/// The most of each kind of finding `check` lists unless the caller asks for more. A project can fail one check for every node and
/// rule, which is thousands of lines for an agent to read, so `check` gives the count of each and the first of them.
const CHECK_DEFAULT: usize = 50;
const CHECK_MAX: usize = 500;

fn check_summary(report: &Report, args: &Value) -> Value {
    let (limit, _) = window(args, CHECK_DEFAULT, CHECK_MAX);
    let (load_errors, errors, warnings) =
        (report.load_errors_list(), findings_list(&report.structure.errors), findings_list(&report.structure.warnings));
    let (failed, ghosts) = (failed_rules(report), report.ghosts_list());
    let totals = json!({
        "load_errors": load_errors.len(), "errors": errors.len(), "warnings": warnings.len(),
        "failed_rules": failed.len(), "ghosts": ghosts.len(),
    });
    let mut hidden = 0;
    let mut first = |list: Vec<Value>| -> Value {
        hidden += list.len().saturating_sub(limit);
        Value::Array(list.into_iter().take(limit).collect())
    };
    let mut out = json!({
        "nodes": report.graph.len(),
        "load_errors": first(load_errors),
        "structure": {"errors": first(errors), "warnings": first(warnings)},
        "failed_rules": first(failed),
        "ghosts": first(ghosts),
        "totals": totals,
        "ok": report.exit_code() == 0,
    });
    if hidden > 0 {
        out["more"] = json!(format!(
            "{hidden} more findings are not listed (`totals` counts every kind). Pass a larger `limit` (up to {CHECK_MAX}), or call get_node for the findings about one node."
        ));
    }
    out
}

/// How the project stands after a change: whole-model totals, and, given a node id, what the checks say about that node.
pub fn standing(report: &Report, id: Option<&str>) -> Value {
    let failing = report.evaluation.results.iter().filter(|r| r.status == Status::Fail);
    let mut out = json!({
        "model": {"ok": report.exit_code() == 0, "errors": report.structure.errors.len(), "failed_rules": failing.clone().count()},
    });
    if let Some(i) = id {
        let about = |list: &[Finding]| -> Vec<Value> {
            let mine: Vec<Finding> =
                list.iter().filter(|f| f.node == i || f.reference.as_deref() == Some(i)).cloned().collect();
            findings_list(&mine)
        };
        out["findings"] = json!({
            "errors": about(&report.structure.errors),
            "warnings": about(&report.structure.warnings),
            "failed_rules": failing.filter(|r| r.node == i).map(result_json).collect::<Vec<_>>(),
        });
    }
    out
}

fn get_node(report: &Report, args: &Value) -> Result<Value, String> {
    let id = args["id"].as_str().ok_or("get_node needs an 'id'")?;
    let node = report.graph.get(id).ok_or(format!("no node with id '{id}'"))?;
    let inbound: Vec<Value> = report
        .graph
        .nodes()
        .flat_map(|o| o.links.iter().filter(|l| l.to == id).map(move |l| json!({"from": o.id, "type": l.kind})))
        .collect();
    let rules: Vec<Value> = report
        .evaluation
        .results
        .iter()
        .filter(|r| r.node == id)
        .map(|r| json!({"rule": r.rule, "severity": r.severity, "status": r.status.as_str()}))
        .collect();
    let mut out = json!({"node": node_to_json(node), "inbound": inbound, "rules": rules});
    if let Some(row) = report.derived.get(id) {
        out["derived"] = crate::derive::row_to_json(row);
    }
    Ok(out)
}

/// Every node below `ancestor` (its children, theirs, and so on), found in one pass over the graph. Walking up from each node instead
/// costs the depth of the tree for every node, which on a long chain is the square of its length. A parent cycle ends the walk.
fn descendants<'a>(report: &'a Report, ancestor: &str) -> std::collections::HashSet<&'a str> {
    let mut children: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for n in report.graph.nodes() {
        if let Some(p) = n.parent.as_deref() {
            children.entry(p).or_default().push(n.id.as_str());
        }
    }
    let mut found = std::collections::HashSet::new();
    let mut todo = vec![ancestor];
    while let Some(p) = todo.pop() {
        for &c in children.get(p).into_iter().flatten() {
            if found.insert(c) {
                todo.push(c);
            }
        }
    }
    found
}

/// How many rows a list answers with when the caller names no `limit`, and the most it will ever give at once.
/// A project can hold thousands of nodes, and an agent pays for every row it is handed.
const LIST_DEFAULT: usize = 50;
const LIST_MAX: usize = 200;

/// One page of an answer: where it starts, how many came back, how many there are in all, and, only when there is more,
/// where the next page starts. `next_offset` being absent means the list is complete.
fn page(total: usize, offset: usize, results: Vec<Value>) -> Value {
    let next = offset.saturating_add(results.len());
    let mut out = json!({"total": total, "offset": offset, "shown": results.len(), "results": results});
    if next < total {
        out["next_offset"] = json!(next);
        out["more"] = json!(format!("{} more. Call again with offset {next}, or narrow the request.", total - next));
    }
    out
}

/// `limit` and `offset` from the arguments, kept inside what a list may give.
fn window(args: &Value, default: usize, max: usize) -> (usize, usize) {
    // the browser build is 32-bit, where a plain `as usize` would wrap a huge number round to a small one
    let size = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    let limit = args["limit"].as_u64().map_or(default, size).clamp(1, max);
    // an offset past 2^32 is past any project, and capping it keeps a 32-bit and a 64-bit build giving the same answer
    (limit, args["offset"].as_u64().map_or(0, size).min(u32::MAX as usize))
}

/// A node as a list shows it: what it is called and where it sits. Fields it does not have are left out, not sent as null.
fn list_row(n: &Node) -> Value {
    let mut row = json!({"id": n.id, "title": n.title});
    for (key, value) in [("type", &n.kind), ("plane", &n.plane), ("parent", &n.parent)] {
        if let Some(v) = value {
            row[key] = json!(v);
        }
    }
    row
}

fn list_nodes(report: &Report, args: &Value) -> Value {
    let want = |k: &str| args[k].as_str();
    let (limit, offset) = window(args, LIST_DEFAULT, LIST_MAX);
    let below = want("under").map(|a| descendants(report, a));
    let all: Vec<&Node> = report
        .graph
        .nodes()
        .filter(|n| want("type").is_none_or(|t| n.kind.as_deref() == Some(t)))
        .filter(|n| want("plane").is_none_or(|p| n.plane.as_deref() == Some(p)))
        .filter(|n| below.as_ref().is_none_or(|d| d.contains(n.id.as_str())))
        .collect();
    page(all.len(), offset, all.iter().skip(offset).take(limit).map(|n| list_row(n)).collect())
}

fn contains_ci(hay: &str, needle_lc: &str) -> Option<usize> {
    let lc = hay.to_lowercase();
    lc.find(needle_lc).map(|b| lc[..b].chars().count())
}

fn snippet(text: &str, at: usize, len: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let from = at.saturating_sub(40).min(chars.len());
    let to = (at + len + 60).min(chars.len());
    let mut s: String = chars[from..to].iter().collect::<String>().replace('\n', " ");
    if from > 0 {
        s.insert(0, '…');
    }
    if to < chars.len() {
        s.push('…');
    }
    s
}

fn search(report: &Report, args: &Value) -> Result<Value, String> {
    let query = args["query"].as_str().ok_or("search needs a 'query'")?.trim().to_lowercase();
    if query.is_empty() {
        return Err("search needs a non-empty 'query'".into());
    }
    let (limit, offset) = window(args, 20, 100);
    let mut rows = Vec::new();
    let mut total = 0;
    for n in report.graph.nodes().filter(|n| args["type"].as_str().is_none_or(|t| n.kind.as_deref() == Some(t))) {
        let mut matched = Vec::new();
        let mut snip = None;
        if n.id.to_lowercase().contains(&query) {
            matched.push("id");
        }
        if n.title.to_lowercase().contains(&query) {
            matched.push("title");
        }
        let fields = serde_json::to_string(&n.fields).unwrap_or_default();
        if let Some(at) = contains_ci(&fields, &query) {
            matched.push("fields");
            snip.get_or_insert_with(|| snippet(&fields, at, query.chars().count()));
        }
        // derived fields (a calculated name) are searched too, so a real name found in a console or an alert finds its node
        let derived = report
            .derived
            .get(&n.id)
            .map(|row| {
                row.values()
                    .filter_map(|d| match d {
                        crate::derive::Derived::Values(v) => Some(v.join("\n")),
                        crate::derive::Derived::Overridden { values, .. } => Some(values.join("\n")),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        if let Some(at) = contains_ci(&derived, &query) {
            matched.push("derived");
            snip.get_or_insert_with(|| snippet(&derived, at, query.chars().count()));
        }
        if let Some(at) = contains_ci(&n.body, &query) {
            matched.push("body");
            snip.get_or_insert_with(|| snippet(&n.body, at, query.chars().count()));
        }
        if matched.is_empty() {
            continue;
        }
        total += 1;
        if total > offset && rows.len() < limit {
            rows.push(json!({"id": n.id, "type": n.kind, "title": n.title, "matched": matched, "snippet": snip}));
        }
    }
    Ok(page(total, offset, rows))
}

fn get_links(report: &Report, args: &Value) -> Result<Value, String> {
    let id = args["id"].as_str().ok_or("get_links needs an 'id'")?;
    let node = report.graph.get(id).ok_or(format!("no node with id '{id}'"))?;
    let outbound: Vec<Value> = node
        .links
        .iter()
        .map(|l| {
            let target = report.graph.get(&l.to);
            json!({"type": l.kind, "to": l.to, "key": l.key, "fields": l.fields, "to_title": target.map(|t| t.title.clone()), "exists": target.is_some()})
        })
        .collect();
    let inbound: Vec<Value> = report
        .graph
        .nodes()
        .flat_map(|o| {
            o.links
                .iter()
                .filter(|l| l.to == id)
                .map(move |l| json!({"from": o.id, "from_title": o.title, "type": l.kind, "key": l.key}))
        })
        .collect();
    Ok(json!({"id": id, "outbound": outbound, "inbound": inbound}))
}

fn rename_edit(report: &Report, args: &Value) -> Result<Value, String> {
    let from = args["from"].as_str().ok_or("rename_node needs 'from'")?;
    let to = args["to"].as_str().ok_or("rename_node needs 'to'")?;
    let edit = rename_node(&report.graph, from, to)?;
    let nodes: Vec<Value> = edit.write.iter().map(node_to_json).collect();
    Ok(json!({"write": nodes, "delete": edit.delete, "renamed": edit.renamed}))
}

/// Dangling links left if node `id` is deleted: who points at it.
pub fn inbound_links(report: &Report, id: &str) -> Vec<Value> {
    report
        .graph
        .nodes()
        .filter(|o| o.id != id)
        .flat_map(|o: &Node| o.links.iter().filter(|l| l.to == id).map(move |l| json!({"from": o.id, "type": l.kind})))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::check;

    fn file(path: &str, text: &str) -> (String, String) {
        (path.to_string(), text.to_string())
    }

    #[test]
    fn a_list_row_leaves_out_what_the_node_does_not_have() {
        let report = check(vec![
            file("bare.md", "---\nid: bare\ntitle: Bare\n---\n"),
            file("p.md", "---\nid: p\ntype: plane\ntitle: P\n---\n"),
            file("full.md", "---\nid: full\ntype: component\ntitle: Full\nplane: p\nparent: bare\n---\n"),
        ]);
        let all = call(&report, "list_nodes", &json!({})).unwrap().unwrap();
        let row = |id: &str| all["results"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone();
        let bare = row("bare");
        assert_eq!(bare, json!({"id": "bare", "title": "Bare"}), "no null type, plane or parent: {bare}");
        assert_eq!(
            row("full"),
            json!({"id": "full", "title": "Full", "type": "component", "plane": "p", "parent": "bare"})
        );
    }

    #[test]
    fn a_page_says_where_the_next_one_starts_only_when_there_is_one() {
        let report =
            check((0..5).map(|i| file(&format!("n{i}.md"), &format!("---\nid: n{i}\ntitle: N\n---\n"))).collect());
        let list = |args: Value| call(&report, "list_nodes", &args).unwrap().unwrap();
        let first = list(json!({"limit": 2}));
        assert_eq!(
            (first["total"].clone(), first["shown"].clone(), first["next_offset"].clone()),
            (json!(5), json!(2), json!(2))
        );
        assert_eq!(first["results"][0]["id"], "n0");
        let second = list(json!({"limit": 2, "offset": 2}));
        assert_eq!((second["results"][0]["id"].clone(), second["next_offset"].clone()), (json!("n2"), json!(4)));
        let last = list(json!({"limit": 2, "offset": 4}));
        assert_eq!((last["shown"].clone(), last["results"][0]["id"].clone()), (json!(1), json!("n4")));
        assert!(last.get("next_offset").is_none() && last.get("more").is_none(), "nothing more: {last}");
        let s = call(&report, "search", &json!({"query": "n", "limit": 2, "offset": 4})).unwrap().unwrap();
        assert_eq!((s["total"].clone(), s["shown"].clone(), s["offset"].clone()), (json!(5), json!(1), json!(4)));
        assert!(s.get("next_offset").is_none());
    }

    #[test]
    fn check_lists_the_first_findings_of_each_kind_and_counts_all_of_them() {
        let mut files = vec![file(
            "rule.md",
            "---\nid: rule\ntype: rule\ntitle: r\nfields:\n  statement: Needs a note\n  severity: warn\n  applies_to: { type: component }\n  check: { require_fields: [note] }\n---\n",
        )];
        for i in 0..60 {
            files.push(file(&format!("c{i:02}.md"), &format!("---\nid: c{i:02}\ntype: component\ntitle: C\n---\n")));
        }
        let report = check(files);
        let first = call(&report, "check", &json!({})).unwrap().unwrap();
        assert_eq!(first["failed_rules"].as_array().unwrap().len(), 50);
        assert_eq!(first["totals"]["failed_rules"], 60);
        assert!(first["more"].as_str().unwrap().contains("10 more findings"), "{first}");
        let wider = call(&report, "check", &json!({"limit": 100})).unwrap().unwrap();
        assert_eq!(wider["failed_rules"].as_array().unwrap().len(), 60);
        assert!(wider.get("more").is_none(), "nothing is left out: {wider}");
        assert_eq!(wider["ok"], first["ok"], "cutting the list does not change the verdict");
        assert_eq!(standing(&report, None)["model"]["failed_rules"], 60, "what a write reports counts them all");
        let one = standing(&report, Some("c07"));
        assert_eq!(one["findings"]["failed_rules"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn under_finds_every_descendant_and_survives_a_cycle_and_a_long_chain() {
        let node = |id: &str, parent: Option<&str>| {
            file(
                &format!("{id}.md"),
                &format!(
                    "---\nid: {id}\ntitle: T\n{}---\n",
                    parent.map(|p| format!("parent: {p}\n")).unwrap_or_default()
                ),
            )
        };
        let under = |r: &Report, a: &str| -> Vec<String> {
            let page = call(r, "list_nodes", &json!({"under": a, "limit": 200})).unwrap().unwrap();
            page["results"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap().to_string()).collect()
        };
        let tree = check(vec![
            node("root", None),
            node("k1", Some("root")),
            node("k2", Some("k1")),
            node("other", None),
            node("orphan", Some("ghost")),
        ]);
        assert_eq!(under(&tree, "root"), ["k1", "k2"]);
        assert_eq!(under(&tree, "k1"), ["k2"]);
        assert_eq!(under(&tree, "ghost"), ["orphan"], "a parent that does not exist still has children");
        assert!(under(&tree, "nope").is_empty());
        let cycle = check(vec![node("a", Some("b")), node("b", Some("a"))]);
        assert_eq!(under(&cycle, "a"), ["a", "b"], "a cycle ends the walk, it does not hang it");
        // a long chain still answers, and quickly (walking up from every node cost the square of its depth)
        let mut files = Vec::new();
        for i in 0..3000 {
            let parent = (i > 0).then(|| format!("n{:04}", i - 1));
            files.push(node(&format!("n{i:04}"), parent.as_deref()));
        }
        let chain = check(files);
        let started = std::time::Instant::now();
        let page = call(&chain, "list_nodes", &json!({"under": "n0000", "limit": 1})).unwrap().unwrap();
        assert_eq!(page["total"], 2999);
        assert!(started.elapsed().as_secs() < 5, "took {:?}", started.elapsed());
    }
}
