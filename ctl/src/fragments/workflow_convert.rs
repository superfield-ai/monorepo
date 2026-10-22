// `forgectl workflow-convert` (`workflow-converter-preview`): the CLI shell
// around `forge_flow::convert`. It reads one file. It writes only when
// `--write` names a path that does not exist yet, and never overwrites.

struct WorkflowConvertArgs {
    file: PathBuf,
    /// Accepted for explicitness: the default is already write-nothing.
    #[allow(dead_code)]
    preview: bool,
    emit: bool,
    json: bool,
    write: Option<PathBuf>,
}

/// Create `path` as a new file holding `text`. `create_new` makes "refuse to
/// overwrite" one atomic step instead of a check followed by a write.
fn write_new_file(path: &std::path::Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                format!(
                    "refusing to overwrite {}: --write only creates a new file",
                    path.display()
                )
            } else {
                format!("cannot create {}: {e}", path.display())
            }
        })?;
    if let Err(e) = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()) {
        drop(f);
        // Our own half-written file, created a moment ago, and nothing else.
        let _ = std::fs::remove_file(path);
        return Err(format!("cannot write {}: {e}", path.display()));
    }
    Ok(())
}

fn run_workflow_convert(args: &WorkflowConvertArgs) -> CommandOutcome {
    let shown = args.file.display().to_string();
    let legacy = match std::fs::read_to_string(&args.file) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Error: cannot read {shown}: {e}");
            return CommandOutcome::failed();
        }
    };
    let conversion = match forge_flow::convert::convert_workflow(&legacy, &shown) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            return CommandOutcome::failed();
        }
    };
    let written = match &args.write {
        Some(path) => {
            if let Err(e) = write_new_file(path, &conversion.converted) {
                eprintln!("Error: {e}");
                return CommandOutcome::failed();
            }
            Some(path.display().to_string())
        }
        None => None,
    };
    if args.json {
        let doc = serde_json::json!({
            "file": shown,
            "equivalent": true,
            "format_version": forge_flow::convert::TARGET_FORMAT_VERSION,
            "mode": format!("{:?}", conversion.mode).to_lowercase(),
            "steps_compared": conversion.steps,
            "diff": conversion.diff,
            "converted": conversion.converted,
            "written": written,
        });
        println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
    } else if args.emit {
        print!("{}", conversion.converted);
    } else {
        let fate = match &written {
            Some(p) => format!("Wrote {p}."),
            None => "Preview only: nothing was written.".to_string(),
        };
        println!(
            "{shown}: equivalent ({} steps compared); format_version {}, mode {}. {fate}",
            conversion.steps,
            forge_flow::convert::TARGET_FORMAT_VERSION,
            format!("{:?}", conversion.mode).to_lowercase()
        );
        print!("{}", conversion.diff);
    }
    CommandOutcome::ok()
}
