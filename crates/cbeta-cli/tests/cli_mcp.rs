//! MCP stdio contract: tools/list five tools + tool call smoke tests.
//!
//! Handshake: spawn `cbeta serve` with piped stdio, JSON-RPC initialize +
//! tools/list (and tools/call). Kill the child; never leave it hanging.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use common::{cbeta_env, mini_corpus, temp_dir};
use serde_json::{json, Value};

const TOOL_NAMES: [&str; 5] = [
    "cbeta_search",
    "cbeta_verify_quote",
    "cbeta_get_passage",
    "cbeta_list_catalog",
    "cbeta_index_info",
];

const CHILD_TIMEOUT: Duration = Duration::from_secs(30);

struct McpChild {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    started: Instant,
}

impl McpChild {
    fn spawn(corpus: &std::path::Path, index: &std::path::Path) -> Self {
        let mut cmd = cbeta_env(corpus, index);
        cmd.arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn cbeta serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            started: Instant::now(),
        }
    }

    fn ensure_alive(&mut self) {
        if self.started.elapsed() > CHILD_TIMEOUT {
            let _ = self.child.kill();
            panic!("cbeta serve exceeded {CHILD_TIMEOUT:?}");
        }
        if let Some(status) = self.child.try_wait().expect("try_wait") {
            let mut err = String::new();
            if let Some(mut e) = self.child.stderr.take() {
                use std::io::Read;
                let _ = e.read_to_string(&mut err);
            }
            panic!("cbeta serve exited early: {status}; stderr={err}");
        }
    }

    fn write_line(&mut self, v: &Value) {
        self.ensure_alive();
        let line = serde_json::to_string(v).expect("serialize rpc");
        writeln!(self.stdin, "{line}").expect("write stdin");
        self.stdin.flush().expect("flush stdin");
    }

    fn read_response(&mut self, expect_id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            self.ensure_alive();
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("timeout waiting for JSON-RPC id={expect_id}");
            }
            let mut line = String::new();
            // Blocking read; bounded by overall CHILD_TIMEOUT via ensure_alive on retries.
            match self.stdout.read_line(&mut line) {
                Ok(0) => {
                    let _ = self.child.kill();
                    panic!("EOF from cbeta serve before id={expect_id}");
                }
                Ok(_) => {
                    let t = line.trim();
                    if t.is_empty() {
                        continue;
                    }
                    let v: Value = serde_json::from_str(t)
                        .unwrap_or_else(|e| panic!("bad JSON-RPC line `{t}`: {e}"));
                    // Skip notifications (no id).
                    if v.get("id").and_then(|i| i.as_u64()) == Some(expect_id) {
                        return v;
                    }
                    if v.get("id").and_then(|i| i.as_i64()) == Some(expect_id as i64) {
                        return v;
                    }
                }
                Err(e) => {
                    let _ = self.child.kill();
                    panic!("read stdout: {e}");
                }
            }
        }
    }

    fn initialize(&mut self) {
        self.write_line(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "cli_mcp", "version": "0.0.1" }
            }
        }));
        let resp = self.read_response(1);
        assert!(resp.get("result").is_some(), "initialize failed: {resp}");
        self.write_line(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
    }

    fn tools_list(&mut self) -> Vec<String> {
        self.write_line(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }));
        let resp = self.read_response(2);
        let tools = resp["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list missing tools: {resp}"));
        tools
            .iter()
            .map(|t| {
                t["name"]
                    .as_str()
                    .unwrap_or_else(|| panic!("tool missing name: {t}"))
                    .to_string()
            })
            .collect()
    }

    fn call_tool(&mut self, id: u64, name: &str, arguments: Value) -> Value {
        self.write_line(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        }));
        let resp = self.read_response(id);
        assert!(
            resp.get("error").is_none(),
            "tools/call {name} error: {resp}"
        );
        let result = resp
            .get("result")
            .unwrap_or_else(|| panic!("tools/call {name} no result: {resp}"));
        // Prefer structuredContent; else parse first text content block as JSON.
        if let Some(sc) = result.get("structuredContent") {
            if !sc.is_null() {
                return sc.clone();
            }
        }
        let content = result
            .get("content")
            .and_then(|c| c.as_array())
            .unwrap_or_else(|| panic!("tools/call {name} no content: {resp}"));
        let text = content
            .iter()
            .find_map(|c| c.get("text").and_then(|t| t.as_str()))
            .unwrap_or_else(|| panic!("tools/call {name} no text: {resp}"));
        serde_json::from_str(text).unwrap_or_else(|e| {
            panic!("tools/call {name} text not JSON: {e}; text={text}; full={resp}")
        })
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn build_mini(corpus: &std::path::Path, index: &std::path::Path) {
    let out = cbeta_env(corpus, index)
        .args(["build", "--scope", "ci-minimal"])
        .output()
        .expect("build");
    assert_eq!(
        out.status.code(),
        Some(0),
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn tools_list_exactly_five() {
    // Given: mini index + cbeta serve on stdio
    let corpus = mini_corpus();
    let index = temp_dir("mcp-list");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);

    // When: initialize + tools/list
    mcp.initialize();
    let mut names = mcp.tools_list();
    names.sort();
    let mut expected = TOOL_NAMES.map(str::to_string).to_vec();
    expected.sort();

    // Then: exactly the five product tools (serve is the process, not a tool)
    assert_eq!(names, expected, "tools/list names mismatch");
    let _ = index;
}

#[test]
fn search_clauses_near() {
    // Given: mini index; MCP search with mode=near + clauses (agent twin of q DSL)
    let corpus = mini_corpus();
    let index = temp_dir("mcp-search");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);
    mcp.initialize();

    // When: cbeta_search mode=near clauses=["真性","有為"]
    let body = mcp.call_tool(
        10,
        "cbeta_search",
        json!({
            "mode": "near",
            "clauses": ["真性", "有為"]
        }),
    );

    // Then: hits include the real T1578 b21 line
    let hits = body["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("expected hits: {body}"));
    assert!(
        hits.iter().any(|h| h["line_id"] == "T30n1578_p0268b21"),
        "expected b21 hit; body={body}"
    );
}

#[test]
fn get_passage_b21() {
    // Given: mini index
    let corpus = mini_corpus();
    let index = temp_dir("mcp-get");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);
    mcp.initialize();

    // When: cbeta_get_passage line_id=b21 (real verse, not ghost a12)
    let body = mcp.call_tool(
        20,
        "cbeta_get_passage",
        json!({
            "line_id": "T30n1578_p0268b21",
            "action": "get"
        }),
    );

    // Then: hit.line_id is b21
    assert_eq!(
        body["hit"]["line_id"], "T30n1578_p0268b21",
        "get body={body}"
    );
}

#[test]
fn verify_quote_json() {
    // Given: mini index
    let corpus = mini_corpus();
    let index = temp_dir("mcp-verify");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);
    mcp.initialize();

    // When: cbeta_verify_quote with exact traditional verse
    let body = mcp.call_tool(
        30,
        "cbeta_verify_quote",
        json!({
            "q": "真性有為空，如幻緣生故"
        }),
    );

    // Then: VerifyReport shape, is_original true, exact_hit b21
    assert_eq!(body["is_original"], true, "verify body={body}");
    assert_eq!(
        body["exact_hit"]["line_id"], "T30n1578_p0268b21",
        "verify body={body}"
    );
}

#[test]
fn list_catalog_mini_t1578() {
    // Given: mini index + stdio MCP (catalog is corpus-side, same five-tool surface)
    let corpus = mini_corpus();
    let index = temp_dir("mcp-catalog");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);
    mcp.initialize();

    // When: tools/call cbeta_list_catalog (no filters → full mini catalog)
    let body = mcp.call_tool(40, "cbeta_list_catalog", json!({}));

    // Then: JSON array includes mini T1578 (not T1585 — mini is T0235+T1578 only)
    let entries = body
        .as_array()
        .unwrap_or_else(|| panic!("catalog expected array: {body}"));
    assert!(
        entries.iter().any(|e| {
            e["work_id"].as_str() == Some("T1578")
                || e.get("work_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.contains("T1578"))
                    .unwrap_or(false)
                || format!("{e}").contains("T1578")
        }),
        "expected T1578 in catalog; body={body}"
    );
}

#[test]
fn index_info_artifact_metadata() {
    // Given: mini index built under isolated CBETA_INDEX
    let corpus = mini_corpus();
    let index = temp_dir("mcp-info");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);
    mcp.initialize();

    // When: tools/call cbeta_index_info
    let body = mcp.call_tool(50, "cbeta_index_info", json!({}));

    // Then: artifact metadata present (tag and/or artifact_id; work_count optional)
    let has_tag = body.get("cbeta_tag").and_then(|v| v.as_str()).is_some();
    let has_artifact = body
        .get("artifact_id")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());
    assert!(
        has_tag || has_artifact,
        "info missing cbeta_tag/artifact_id: {body}"
    );
}

#[test]
fn cli_search_clauses_flag_rejected() {
    // Given: CLI has no --clauses (MCP-only SearchArgs.clauses); clap must reject
    let corpus = mini_corpus();
    let index = temp_dir("mcp-clauses-cli");
    // When: cbeta search --clauses foo (do not invent the flag on product)
    let out = cbeta_env(&corpus, &index)
        .args(["search", "--clauses", "foo"])
        .output()
        .expect("run cbeta search --clauses");
    // Then: usage exit 2 (unknown argument), not a silent accept
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected clap reject --clauses exit 2; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("clauses") || err.contains("unexpected") || err.contains("unrecognized"),
        "stderr should mention unknown --clauses; stderr={err}"
    );
}

#[test]
fn mcp_search_filters_paging_script_and_compact_json() {
    let corpus = mini_corpus();
    let index = temp_dir("mcp-search-full");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);
    mcp.initialize();

    let body = mcp.call_tool(
        101,
        "cbeta_search",
        json!({
            "q": "空",
            "work": ["T1578"],
            "type": ["lun"],
            "limit": 1,
            "offset": 0,
            "script": "s"
        }),
    );
    let hits = body["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1, "limit=1 must return 1 hit; body={body}");
    assert_eq!(hits[0]["work_id"], "T1578");
    assert!(body["total"].as_u64().unwrap_or(0) >= 2);
    assert_eq!(body["has_more"], true);
    let text_raw = hits[0]["text_raw"].as_str().unwrap_or("");
    assert!(
        text_raw.contains('为') || text_raw.contains('无'),
        "script=s must output Simplified; got {text_raw}"
    );

    let near = mcp.call_tool(
        102,
        "cbeta_search",
        json!({
            "mode": "near",
            "clauses": ["真性", "缘生"],
            "within_chars": 9
        }),
    );
    assert!(
        near["hits"]
            .as_array()
            .is_some_and(|a| a.iter().any(|h| h["line_id"] == "T30n1578_p0268b21")),
        "within_chars=9 should hit b21; got {near}"
    );
}

#[test]
fn mcp_verify_substring_and_multiline() {
    let corpus = mini_corpus();
    let index = temp_dir("mcp-verify-multi");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);
    mcp.initialize();

    let sub = mcp.call_tool(201, "cbeta_verify_quote", json!({ "q": "真性有為空" }));
    assert_eq!(
        sub["is_original"], true,
        "substring must be original: {sub}"
    );
    assert_eq!(sub["exact_hit"]["line_id"], "T30n1578_p0268b21");

    let multi = mcp.call_tool(
        202,
        "cbeta_verify_quote",
        json!({ "q": "真性有為空，如幻緣生故，無為無有實" }),
    );
    assert_eq!(
        multi["is_original"], true,
        "cross-line must be original: {multi}"
    );
    let matched = multi["matched_lines"].as_array().expect("matched_lines");
    assert_eq!(matched.len(), 2, "must span b21+b22: {multi}");
}

#[test]
fn mcp_get_passage_read_paged_and_script_s() {
    let corpus = mini_corpus();
    let index = temp_dir("mcp-read-paged");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);
    mcp.initialize();

    let read = mcp.call_tool(
        301,
        "cbeta_get_passage",
        json!({
            "action": "read",
            "work": "T1578",
            "juan": 1,
            "limit": 1,
            "offset": 0,
            "start_line_id": "T30n1578_p0268b21",
            "script": "s"
        }),
    );
    assert_eq!(read["total"], 2);
    assert_eq!(read["has_more"], true);
    let hits = read["hits"].as_array().expect("hits");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["line_id"], "T30n1578_p0268b21");
    assert!(hits[0]["title"].as_str().unwrap_or("").contains('论'));
}

#[test]
fn mcp_list_catalog_simplified_and_paged() {
    let corpus = mini_corpus();
    let index = temp_dir("mcp-cat-simp");
    build_mini(&corpus, &index);
    let mut mcp = McpChild::spawn(&corpus, &index);
    mcp.initialize();

    let cat = mcp.call_tool(
        401,
        "cbeta_list_catalog",
        json!({
            "author": ["鸠摩罗什"],
            "title": ["金刚"],
            "limit": 1,
            "offset": 0
        }),
    );
    let arr = cat.as_array().expect("top-level JSON array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["work_id"], "T0235");
}

// Silence unused import warning if Command is only used via cbeta_env path.
#[allow(dead_code)]
fn _bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_cbeta"))
}
