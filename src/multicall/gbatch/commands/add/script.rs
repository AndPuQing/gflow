use crate::multicall::gbatch::cli;
use anyhow::{anyhow, Context, Result};
use clap::Parser;
use std::{collections::HashMap, fs, path::PathBuf};

/// Substitute {param_name} patterns in command with actual values (for preview only)
pub(super) fn preview_substitute(command: &str, parameters: &HashMap<String, String>) -> String {
    let mut result = command.to_string();
    for (param_name, value) in parameters {
        let pattern = format!("{{{}}}", param_name);
        result = result.replace(&pattern, value);
    }
    result
}

/// Substitute {param_name} patterns in template with actual values
pub(super) fn substitute_template(template: &str, parameters: &HashMap<String, String>) -> String {
    let mut result = template.to_string();
    for (param_name, value) in parameters {
        let pattern = format!("{{{}}}", param_name);
        let sanitized_value = gflow::tmux::normalize_session_name(value);
        result = result.replace(&pattern, &sanitized_value);
    }
    result
}

/// Parse parameter file (CSV format)
/// Returns a vector of parameter sets, one per row
pub(super) fn parse_param_file(path: &PathBuf) -> Result<Vec<HashMap<String, String>>> {
    let mut reader = csv::Reader::from_path(path).context("Failed to read parameter file")?;

    let headers: Vec<String> = reader
        .headers()?
        .iter()
        .map(|h| h.trim().to_string())
        .collect();

    if headers.is_empty() {
        return Err(anyhow!("CSV file must have a header row"));
    }

    let mut param_sets = Vec::new();
    for result in reader.records() {
        let record = result?;
        let mut params = HashMap::new();

        for (i, value) in record.iter().enumerate() {
            if let Some(header) = headers.get(i) {
                params.insert(header.clone(), value.trim().to_string());
            }
        }

        param_sets.push(params);
    }

    if param_sets.is_empty() {
        return Err(anyhow!("CSV file contains no data rows"));
    }

    Ok(param_sets)
}

pub(super) fn parse_script_for_args(script_path: &PathBuf) -> Result<cli::AddArgs> {
    let content = fs::read_to_string(script_path).context("Failed to read script file")?;
    parse_script_content_for_args(&content)
}

pub(super) fn parse_script_content_for_args(content: &str) -> Result<cli::AddArgs> {
    let gflow_lines: Vec<&str> = content
        .lines()
        .filter(|line| line.starts_with("# GFLOW"))
        .map(|line| line.trim_start_matches("# GFLOW").trim())
        .collect();

    if gflow_lines.is_empty() {
        return Ok(cli::AddArgs {
            script_or_command: vec![],
            begin: None,
            off_hours: false,
            conda_env: None,
            gpus: None,
            shared: false,
            priority: None,
            depends_on: None,
            depends_on_all: None,
            depends_on_any: None,
            no_auto_cancel: false,
            array: None,
            time: None,
            memory: None,
            gpu_memory: None,
            name: None,
            auto_close: false,
            param: vec![],
            dry_run: false,
            max_concurrent: None,
            max_retries: None,
            param_file: None,
            name_template: None,
            project: None,
            notify_email: vec![],
            notify_on: vec![],
        });
    }

    let args_str = gflow_lines.join(" ");
    // Add a dummy positional arg since we only care about the options
    let full_args = format!("gbatch {args_str} dummy");
    let parsed = cli::GBatch::try_parse_from(full_args.split_whitespace())?;
    Ok(parsed.add_args)
}

pub(super) fn save_stdin_to_temp_file(content: &str) -> Result<PathBuf> {
    use std::io::Write;

    // Create a temporary file in the system temp directory
    let temp_dir = std::env::temp_dir();
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros();
    let temp_path = temp_dir.join(format!("gflow_stdin_{}.sh", timestamp));

    let mut file =
        fs::File::create(&temp_path).context("Failed to create temporary script file")?;
    file.write_all(content.as_bytes())
        .context("Failed to write to temporary script file")?;

    // Make the file executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = file.metadata()?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&temp_path, perms)?;
    }

    Ok(temp_path)
}
