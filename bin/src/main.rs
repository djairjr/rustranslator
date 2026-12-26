//! rustranslator — command line and MCP server.
//!
//! Two subcommands:
//!   * `config show` — checks what the program REALLY read, instead of assuming which file it
//!     came from;
//!   * `mcp` — starts the MCP server, over stdio (the client spawns it) or HTTP (systemd keeps
//!     it alive).

mod mcp;

use rustranslator_core::config;
use std::path::PathBuf;
use std::process::ExitCode;

const HELP: &str = "\
rustranslator — markdown translation: the local translator writes, the cloud reviewer checks.

USAGE:
    rustranslator config show [--config <path>]
    rustranslator translate <file.md|-> [--name <stem>] [--target ll-XX] [--from N] [--limit N]
                            [--force] [--quiet] [--no-review] [-o - | --stdout]
    rustranslator parse <file.md>
    rustranslator mcp [--transport stdio|http] [--address 127.0.0.1:9720]

  `translate` walks the document, translates every block, records each verdict, and writes the
  translated document next to the source as `<name>_<locale>.md`. It is resumable: a block already
  in the registry is skipped, so stopping and starting again costs nothing.
  `translate -` reads the document from standard input (until EOF); `--name <stem>` is then
  required, and stands where the file stem stands: the registry (`<stem>.pipeline.jsonl`), the
  task file, the report and the output `<stem>_<locale>.md`, all in the output directory. With a
  file, `--name` is an error. Standard output carries only the path of the translated document —
  or the document itself with `-o -` (`--stdout`); progress and the report go to standard error.
    ocr-rust book.pdf -l eng -f md -o - | rustranslator translate - --name book --target pt-BR
  (`-l` is the language of the PDF: `ocr-rust` stops and asks for it when it cannot detect it.)
  The reviewer is optional: leave `reviewer` out of the configuration, or pass `--no-review`,
  and the translator's text is final — nothing is checked and no block is flagged for review.
  `parse` prints the document's blocks as JSON lines — one per block, with the line it came
  from. It is how the parser is inspected, and how the port is compared against the golden
  corpus: no model is called, so the comparison costs nothing and proves exactly one thing.
  `--transport stdio` (default) — the MCP client spawns the process and holds the pipes.
  `--transport http`            — serves on http://<address>/mcp; this is the mode systemd can
                                  keep alive, because it does not depend on a client.

OPTIONS:
    --config <path>   use this file, ignoring the search order
    -h, --help        this help
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }

    // --config may appear anywhere; we pull it out before dispatching.
    let explicit: Option<PathBuf> = match args.iter().position(|a| a == "--config") {
        Some(i) => match args.get(i + 1) {
            Some(p) => Some(PathBuf::from(p)),
            None => {
                eprintln!("error: --config requires a path");
                return ExitCode::from(2);
            }
        },
        None => None,
    };
    let rest: Vec<&String> = args.iter().filter(|a| *a != "--config").collect();

    match (rest.first().map(|s| s.as_str()), rest.get(1).map(|s| s.as_str())) {
        (Some("config"), Some("show")) => show_config(explicit.as_deref()),
        (Some("translate"), Some(path)) => translate_file(path, &args, explicit.as_deref()),
        (Some("parse"), Some(path)) => parse_file(path),
        (Some("mcp"), _) => serve_mcp(&args),
        (Some("config"), _) => {
            eprintln!("error: usage: rustranslator config show [--config <path>]");
            ExitCode::from(2)
        }
        (Some(other), _) => {
            eprintln!("error: unknown subcommand: {other}\n\n{HELP}");
            ExitCode::from(2)
        }
        (None, _) => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
    }
}

fn show_config(explicit: Option<&std::path::Path>) -> ExitCode {
    let env = config::Environment::real();
    let (path, cfg) = match config::resolve(explicit, &env) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };

    println!("file      {}", path.display());
    println!("target    {}", cfg.target);
    println!("output    {}", config::expand_tilde(&cfg.output, &env).display());
    println!();
    for (label, role) in [("translator", Some(&cfg.translator)), ("reviewer", cfg.reviewer.as_ref())] {
        let Some(role) = role else {
            println!("[{label}]");
            println!("  (not configured — translations are accepted without review)");
            continue;
        };
        println!("[{label}]");
        println!("  base_url  {}", role.base_url);
        println!("  model     {}", role.model);
        println!("  api_key   {}", config::mask_secret(&role.api_key));
        if let Some(t) = role.temperature {
            println!("  temperature       {t}");
        }
        if let Some(p) = role.top_p {
            println!("  top_p             {p}");
        }
        if let Some(k) = role.top_k {
            println!("  top_k             {k}");
        }
        if let Some(r) = role.repeat_penalty {
            println!("  repeat_penalty    {r}");
        }
        if let Some(f) = &role.response_format {
            println!("  response_format   {f}");
        }
    }

    if let Some(warning) = config::permission_warning(&path, &cfg) {
        println!();
        eprintln!("{warning}");
    }

    ExitCode::SUCCESS
}

/// Prints the document's blocks as JSON lines — one per block, in order.
///
/// This is the parser made visible, and it is what turns the port into something measurable: the
/// output can be compared against the registry, block by block. The count goes
/// to **stderr**, because stdout is the data and a reader piping it into a comparison should not
/// have to skip a stray line.
fn parse_file(path: &str) -> ExitCode {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("error: could not read {path}: {e}");
            return ExitCode::from(1);
        }
    };

    let blocks = match rustranslator_core::parser::parse(&text) {
        Ok(blocks) => blocks,
        Err(e) => {
            eprintln!("error: could not read the markdown: {e}");
            return ExitCode::from(1);
        }
    };
    for block in &blocks {
        match serde_json::to_string(block) {
            Ok(line) => println!("{line}"),
            Err(e) => {
                eprintln!("error: could not serialise a block: {e}");
                return ExitCode::from(1);
            }
        }
    }

    let prose = blocks.iter().filter(|b| b.kind == rustranslator_core::parser::Kind::Prose).count();
    let table = blocks.len() - prose;
    eprintln!("{} blocks ({prose} prose, {table} table)", blocks.len());
    ExitCode::SUCCESS
}

/// Reads the whole document from standard input, until EOF.
fn read_stdin_document() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .read_to_end(&mut bytes)
        .map_err(|e| format!("could not read standard input: {e}"))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| "standard input is not valid UTF-8".to_string())?;
    if text.trim().is_empty() {
        return Err("standard input is empty".to_string());
    }
    Ok(text)
}

/// Translates a document, end to end.
///
/// The input is a path, or `-` for standard input (then `--name` stands where the file stem
/// stands). Standard output carries one thing only: the path of the translated document, or the
/// document itself with `-o -` / `--stdout`. Everything else — progress, the report — goes to
/// standard error, so the command can sit in a pipeline.
///
/// The exit code says what happened without anyone having to read the output: 0 everything was
/// approved, 1 something needs a person, 2 the run could not even start. A caller that pipes this
/// into a script can branch on it.
fn translate_file(path: &str, args: &[String], explicit: Option<&std::path::Path>) -> ExitCode {
    use rustranslator_core::{config, engine};
    use std::io::Write;
    use std::sync::atomic::AtomicBool;

    let from_stdin = path == "-";

    // Cheapest checks first, and before anything is read or written.
    let values = option_value(args, "--name").and_then(|name| {
        Ok((
            name,
            option_value(args, "--target")?,
            option_number(args, "--from")?,
            option_number(args, "--limit")?,
        ))
    });
    let (name, target, from, limit) = match values {
        Ok(values) => values,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    match (&name, from_stdin) {
        (None, true) => {
            eprintln!("error: reading from standard input needs --name <stem>");
            return ExitCode::from(2);
        }
        (Some(_), false) => {
            eprintln!("error: --name only applies when the input is `-` (standard input)");
            return ExitCode::from(2);
        }
        (Some(n), true) => {
            if let Err(e) = engine::validate_name(n) {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        }
        (None, false) => {}
    }
    let to_stdout = args.iter().any(|a| a == "--stdout")
        || match args.iter().position(|a| a == "-o") {
            Some(i) if args.get(i + 1).map(String::as_str) == Some("-") => true,
            Some(_) => {
                eprintln!("error: -o only accepts `-` (the document on standard output)");
                return ExitCode::from(2);
            }
            None => false,
        };

    let env = config::Environment::real();
    let (config_path, mut cfg) = match config::resolve(explicit, &env) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };

    if let Some(warning) = config::permission_warning(&config_path, &cfg) {
        eprintln!("{warning}");
    }

    // `--no-review` wins over the configuration, for this run only.
    if args.iter().any(|a| a == "--no-review") {
        cfg.reviewer = None;
    }

    let options = engine::Options {
        target,
        from,
        limit,
        force: args.iter().any(|a| a == "--force"),
        out_dir: config::expand_tilde(&cfg.output, &env),
        doc_destination: None,
        verbose: !args.iter().any(|a| a == "--quiet"),
        write_document: !to_stdout,
    };

    let stdin_text = if from_stdin {
        match read_stdin_document() {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        }
    } else {
        let document = std::path::Path::new(path);
        if !document.is_file() {
            eprintln!("error: {path} is not a file");
            return ExitCode::from(2);
        }
        None
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: could not start the async runtime: {e}");
            return ExitCode::from(2);
        }
    };

    // Nothing installs a signal handler here on purpose: Ctrl-C kills the process, the registry
    // already holds every finished block, and the next run picks up from there.
    let cancel = AtomicBool::new(false);
    let result = match (&stdin_text, &name) {
        (Some(text), Some(name)) => {
            // The output name is derived from a path that need not exist: `<out_dir>/<name>.md`
            // gives `<out_dir>/<name>_<locale>.md`, next to the registry.
            let source = options.out_dir.join(format!("{name}.md"));
            runtime.block_on(engine::run_text(name, &source, text, &cfg, &options, &cancel))
        }
        _ => runtime.block_on(engine::run(std::path::Path::new(path), &cfg, &options, &cancel)),
    };
    let summary = match result {
        Ok(summary) => summary,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };

    // The report goes to standard error: standard output belongs to the result.
    eprintln!("document   {}", summary.output.display());
    eprintln!("report     {}", summary.report.display());
    eprintln!("registry   {}", summary.registry.display());
    eprintln!(
        "blocks     {} in the document, {} translated now, {} already done",
        summary.units, summary.translated, summary.skipped
    );
    eprintln!(
        "verdicts   {} approved, {} corrected, {} undecided, {} refused",
        summary.approved, summary.corrected, summary.undecided, summary.lost
    );
    if summary.unreviewed > 0 {
        eprintln!("unreviewed {} translated with no reviewer", summary.unreviewed);
    }
    if summary.cancelled {
        eprintln!("cancelled  yes — the registry holds what was finished");
    }

    let mut stdout = std::io::stdout().lock();
    let written = match &summary.rendered {
        Some(document) => stdout.write_all(document.as_bytes()),
        None => writeln!(stdout, "{}", summary.output.display()),
    };
    if let Err(e) = written.and_then(|_| stdout.flush()) {
        eprintln!("error: could not write to standard output: {e}");
        return ExitCode::from(2);
    }

    // Something to read means something to answer for.
    if summary.corrected + summary.undecided + summary.lost > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// The value of an option of `translate`. A flag with nothing after it, or followed by another
/// option, is a missing value: `--name --force` must not create a document called `--force`.
fn option_value(args: &[String], flag: &str) -> Result<Option<String>, String> {
    let Some(i) = args.iter().position(|a| a == flag) else {
        return Ok(None);
    };
    match args.get(i + 1) {
        Some(value) if !value.starts_with('-') => Ok(Some(value.clone())),
        _ => Err(format!("{flag} needs a value")),
    }
}

/// A numeric option; absent means `0`. A value that is not a number is an error, never `0`:
/// `--limit 1O` would otherwise translate the whole document.
fn option_number(args: &[String], flag: &str) -> Result<usize, String> {
    match option_value(args, flag)? {
        None => Ok(0),
        Some(v) => v
            .parse()
            .map_err(|_| format!("{flag} needs a number, got {v:?}")),
    }
}

/// The value that follows a flag, if the flag is present.
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// Starts the MCP server on the requested transport.
///
/// Over stdio, nothing here may write to stdout: stdout is the protocol channel, and a stray
/// `println!` corrupts the conversation with the client. Diagnostics go to stderr — in both
/// modes.
fn serve_mcp(args: &[String]) -> ExitCode {
    let transport = flag_value(args, "--transport").unwrap_or_else(|| "stdio".to_string());
    let address = flag_value(args, "--address").unwrap_or_else(|| "127.0.0.1:9720".to_string());

    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: could not start the async runtime: {e}");
            return ExitCode::from(1);
        }
    };

    let result = match transport.as_str() {
        "stdio" => rt.block_on(mcp::serve()),
        "http" => rt.block_on(mcp::serve_http(&address)),
        other => {
            eprintln!("error: unknown transport: {other:?} — use \"stdio\" or \"http\"");
            return ExitCode::from(2);
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error in the MCP server: {e}");
            ExitCode::from(1)
        }
    }
}
