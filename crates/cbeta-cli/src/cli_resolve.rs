//! Map clap [`Cli`](crate::cli_args::Cli) into a transport-neutral precursor.

use cbeta_core::{Action, Filters, Format};

use crate::cli_args::{Cli, Cmds};

/// Resolved clap values before `parse_query` / product dispatch.
#[derive(Default)]
pub struct CliOut {
    pub action: Action,
    pub q: Option<String>,
    pub json: bool,
    /// CLI `--mode` override; applied to `parsed_query` after parse.
    pub mode: Option<String>,
    pub explain: bool,
    pub plain: bool,
    /// Display script (`s`/`t`); display-only, never mutates `line_id` / index.
    pub script: Option<String>,
    pub filters: Filters,
    /// `-C` / `--context` for Get.
    pub context: u32,
    /// `--copy` (global); notes block on stdout, no OS clipboard.
    pub copy: bool,
    /// `--save` name (`last` only once validated in main).
    pub save: Option<String>,
    /// `--from` name (`last` only once validated in main).
    pub from: Option<String>,
    /// `--index` 1-based hit rank within a saved session.
    pub hit_index: Option<u32>,
    /// `--limit` page cap (search/catalog/read).
    pub limit: Option<usize>,
    /// `--offset` 0-based page offset.
    pub offset: usize,
    /// `--within` proximity character window override.
    pub within: Option<u32>,
    /// `read --start-line` cursor.
    pub start_line: Option<String>,
    /// Target shell for [`Action::Completion`]; kept here so cbeta-core stays clap-free.
    pub shell: Option<clap_complete::Shell>,
    /// `serve --http ADDR`; None means stdio MCP.
    pub http: Option<String>,
    /// `serve --stateless`.
    pub stateless: bool,
    /// `serve --session-ttl`.
    pub session_ttl: Option<u64>,
    /// `serve --allowed-host`.
    pub allowed_hosts: Vec<String>,
    /// `serve --auth-token`.
    pub auth_token: Option<String>,
    /// `serve --max-concurrency`.
    pub max_concurrency: Option<usize>,
    /// `fetch --release` / concrete release tag string.
    pub release: Option<String>,
    /// `releases --remote`.
    pub remote: bool,
    /// `pull --apply`.
    pub apply: bool,
    /// `build --full`.
    pub full: bool,
    /// `prune --dry-run`.
    pub dry_run: bool,
    /// `use --default TAG`.
    pub default_tag: Option<String>,
    /// `use --scope` / `fetch --scope` (build keeps scope in `q`).
    pub scope: Option<String>,
}

fn merge_filters(cli: &Cli) -> Filters {
    Filters {
        canons: cli.canon.iter().cloned().collect(),
        authors: cli.authors.clone(),
        types: cli.types.clone(),
        works: cli.works.clone(),
        titles: cli.titles.clone(),
        categories: cli.categories.clone(),
        dynasties: cli.dynasties.clone(),
        juans: cli.juans.clone(),
    }
}

/// Map clap parse result to action + flags + filters.
pub fn resolve(cli: Cli) -> CliOut {
    let filters = merge_filters(&cli);
    let mut out = CliOut {
        action: Action::Search,
        q: cli.query,
        json: cli.json,
        mode: cli.mode,
        explain: cli.explain,
        plain: cli.plain,
        script: cli.script,
        filters,
        copy: cli.copy,
        save: cli.save,
        from: cli.from,
        hit_index: cli.index,
        limit: cli.limit,
        offset: cli.offset,
        within: cli.within,
        ..CliOut::default()
    };
    match cli.command {
        None => {}
        Some(Cmds::Search { q }) => {
            out.q = q;
        }
        Some(Cmds::Verify { text }) => {
            out.action = Action::Verify;
            out.q = Some(text);
            out.mode = None;
        }
        Some(Cmds::Get { line_id, context }) => {
            out.action = Action::Get;
            out.q = line_id;
            out.mode = None;
            out.explain = false;
            out.filters = Filters::default();
            out.context = context;
        }
        Some(Cmds::Read { work, start_line }) => {
            out.action = Action::Read;
            out.q = Some(work);
            out.mode = None;
            out.explain = false;
            out.start_line = start_line;
        }
        Some(Cmds::Cite { line_id }) => {
            out.action = Action::Cite;
            out.q = Some(line_id);
            out.mode = None;
            out.explain = false;
            out.filters = Filters::default();
        }
        Some(Cmds::Catalog) => {
            out.action = Action::Catalog;
            out.q = None;
            out.mode = None;
            out.explain = false;
        }
        Some(Cmds::Info) => {
            out.action = Action::Info;
            out.q = None;
            out.mode = None;
            out.explain = false;
            out.filters = Filters::default();
        }
        Some(Cmds::Build { scope, full }) => {
            out.action = Action::Build;
            out.q = scope;
            out.full = full;
            out.mode = None;
            out.explain = false;
            out.script = None;
            out.filters = Filters::default();
        }
        Some(Cmds::Bench { scope }) => {
            out.action = Action::Bench;
            out.q = scope;
            out.mode = None;
            out.explain = false;
            out.filters = Filters::default();
        }
        Some(Cmds::Serve {
            http,
            stateless,
            session_ttl,
            allowed_hosts,
            auth_token,
            max_concurrency,
        }) => {
            out.action = Action::Serve;
            out.q = None;
            out.json = false;
            out.mode = None;
            out.explain = false;
            out.plain = false;
            out.script = None;
            out.filters = Filters::default();
            out.copy = false;
            out.save = None;
            out.from = None;
            out.hit_index = None;
            out.http = http;
            out.stateless = stateless;
            out.session_ttl = session_ttl;
            out.allowed_hosts = allowed_hosts;
            out.auth_token = auth_token;
            out.max_concurrency = max_concurrency;
        }
        Some(Cmds::Completion { shell }) => {
            out.action = Action::Completion;
            out.q = None;
            out.json = false;
            out.mode = None;
            out.explain = false;
            out.plain = false;
            out.script = None;
            out.filters = Filters::default();
            out.copy = false;
            out.save = None;
            out.from = None;
            out.hit_index = None;
            out.shell = Some(shell);
        }
        Some(Cmds::Fetch { release, scope }) => {
            out.action = Action::Fetch;
            out.q = Some(release.clone());
            out.release = Some(release);
            out.scope = scope;
            out.mode = None;
            out.explain = false;
            out.script = None;
            out.filters = Filters::default();
        }
        Some(Cmds::Releases { remote }) => {
            out.action = Action::Releases;
            out.q = None;
            out.remote = remote;
            out.mode = None;
            out.explain = false;
            out.filters = Filters::default();
        }
        Some(Cmds::Use {
            tag,
            scope,
            default_tag,
        }) => {
            out.action = Action::Use;
            out.q = tag;
            out.scope = scope;
            out.default_tag = default_tag;
            out.mode = None;
            out.explain = false;
            out.script = None;
            out.filters = Filters::default();
        }
        Some(Cmds::Current) => {
            out.action = Action::Current;
            out.q = None;
            out.mode = None;
            out.explain = false;
            out.filters = Filters::default();
        }
        Some(Cmds::Pull { apply }) => {
            out.action = Action::Pull;
            out.q = None;
            out.apply = apply;
            out.mode = None;
            out.explain = false;
            out.filters = Filters::default();
        }
        Some(Cmds::Gc) => {
            out.action = Action::Gc;
            out.q = None;
            out.mode = None;
            out.explain = false;
            out.filters = Filters::default();
        }
        Some(Cmds::Prune { tag, dry_run }) => {
            out.action = Action::Prune;
            out.q = tag;
            out.dry_run = dry_run;
            out.mode = None;
            out.explain = false;
            out.filters = Filters::default();
        }
    }
    out
}

/// Map json/plain flags to [`Format`].
pub fn format_of(json: bool, plain: bool) -> Format {
    if json {
        Format::Json
    } else if plain {
        Format::Plain
    } else {
        Format::Tty
    }
}
