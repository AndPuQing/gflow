mod builder;
mod script;
mod validation;

use builder::{build_job, build_job_with_params};
#[cfg(test)]
use script::parse_script_content_for_args;
use script::{parse_param_file, preview_substitute};
#[cfg(test)]
use validation::resolve_job_notifications;
use validation::validate_project;

use crate::multicall::gbatch::cli;
use anyhow::{Context, Result};
use gflow::client::Client;
use gflow::utils::parsers::parse_array_spec;
use gflow::utils::{generate_param_combinations, parse_param_spec};
use std::io::Read;

pub(crate) async fn handle_add(
    config: &gflow::config::Config,
    add_args: cli::AddArgs,
    use_stdin: bool,
) -> Result<()> {
    let client = Client::build(config).context("Failed to build client")?;

    // Read stdin content if needed
    let stdin_content = if use_stdin {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .context("Failed to read from stdin")?;
        if buffer.trim().is_empty() {
            anyhow::bail!("No content provided via stdin");
        }
        Some(buffer)
    } else {
        None
    };

    // Validation: --param and --array are mutually exclusive
    if !add_args.param.is_empty() && add_args.array.is_some() {
        anyhow::bail!("Cannot use both --param and --array together");
    }

    // Validation: --param-file and --array are mutually exclusive
    if add_args.param_file.is_some() && add_args.array.is_some() {
        anyhow::bail!("Cannot use both --param-file and --array together");
    }

    // Handle --param-file mode
    if let Some(ref param_file) = add_args.param_file {
        let mut param_combinations = parse_param_file(param_file)?;

        // If --param flags are also provided, merge them with cartesian product
        if !add_args.param.is_empty() {
            let mut param_specs = Vec::new();
            for spec in &add_args.param {
                param_specs.push(parse_param_spec(spec)?);
            }
            let cli_combinations = generate_param_combinations(&param_specs);

            // Cartesian product of file params with CLI params
            let mut merged = Vec::new();
            for file_params in &param_combinations {
                for cli_params in &cli_combinations {
                    let mut combined = file_params.clone();
                    combined.extend(cli_params.clone());
                    merged.push(combined);
                }
            }
            param_combinations = merged;
        }

        // Generate group_id if max_concurrent is specified
        let group_id = if add_args.max_concurrent.is_some() {
            Some(uuid::Uuid::new_v4())
        } else {
            None
        };

        // Dry-run mode: preview without submitting
        if add_args.dry_run {
            println!("Would submit {} batch job(s):", param_combinations.len());
            for (idx, params) in param_combinations.iter().enumerate() {
                let job = build_job_with_params(&add_args, params, &client, stdin_content.as_ref())
                    .await?;

                // Show preview
                let mut cmd = if let Some(c) = &job.command {
                    c.to_string()
                } else if let Some(s) = &job.script {
                    s.to_string_lossy().to_string()
                } else {
                    String::new()
                };
                // Apply substitution for preview
                cmd = preview_substitute(&cmd, params);
                println!("  [{}] {} (GPUs: {})", idx + 1, cmd, job.gpus);
            }
            return Ok(());
        }

        // Build all jobs first
        let mut jobs = Vec::with_capacity(param_combinations.len());
        for params in &param_combinations {
            let mut job =
                build_job_with_params(&add_args, params, &client, stdin_content.as_ref()).await?;
            // Validate project
            validate_project(&mut job, config)?;
            // Assign group_id and max_concurrent if needed
            job.group_id = group_id;
            job.max_concurrent = add_args.max_concurrent;
            jobs.push(job);
        }

        // Submit in batch
        let responses = client
            .add_jobs(jobs)
            .await
            .context("Failed to add batch jobs")?;

        // Show group_id if jobs are part of a group
        if let Some(ref gid) = group_id {
            println!(
                "Submitted {} batch jobs with group_id: {}",
                responses.len(),
                gid
            );
            println!(
                "  (You can update the limit with: gctl set-limit {} <N>)",
                responses[0].id
            );
        }

        for response in responses {
            println!(
                "Submitted batch job {} ({})",
                response.id, response.run_name
            );
        }

        return Ok(());
    }

    // Handle --param mode
    if !add_args.param.is_empty() {
        // Parse all parameter specs
        let mut param_specs = Vec::new();
        for spec in &add_args.param {
            param_specs.push(parse_param_spec(spec)?);
        }

        // Generate cartesian product
        let param_combinations = generate_param_combinations(&param_specs);

        // Generate group_id if max_concurrent is specified
        let group_id = if add_args.max_concurrent.is_some() {
            Some(uuid::Uuid::new_v4())
        } else {
            None
        };

        // Dry-run mode: preview without submitting
        if add_args.dry_run {
            println!("Would submit {} batch job(s):", param_combinations.len());
            for (idx, params) in param_combinations.iter().enumerate() {
                let job = build_job_with_params(&add_args, params, &client, stdin_content.as_ref())
                    .await?;

                // Show preview
                let mut cmd = if let Some(c) = &job.command {
                    c.to_string()
                } else if let Some(s) = &job.script {
                    s.to_string_lossy().to_string()
                } else {
                    String::new()
                };
                // Apply substitution for preview
                cmd = preview_substitute(&cmd, params);
                println!("  [{}] {} (GPUs: {})", idx + 1, cmd, job.gpus);
            }
            return Ok(());
        }

        // Build all jobs first
        let mut jobs = Vec::with_capacity(param_combinations.len());
        for params in &param_combinations {
            let mut job =
                build_job_with_params(&add_args, params, &client, stdin_content.as_ref()).await?;
            // Validate project
            validate_project(&mut job, config)?;
            // Assign group_id and max_concurrent if needed
            job.group_id = group_id;
            job.max_concurrent = add_args.max_concurrent;
            jobs.push(job);
        }

        // Submit in batch
        let responses = client
            .add_jobs(jobs)
            .await
            .context("Failed to add batch jobs")?;

        // Show group_id if jobs are part of a group
        if let Some(ref gid) = group_id {
            println!(
                "Submitted {} batch jobs with group_id: {}",
                responses.len(),
                gid
            );
            println!(
                "  (You can update the limit with: gctl set-limit {} <N>)",
                responses[0].id
            );
        }

        for response in responses {
            println!(
                "Submitted batch job {} ({})",
                response.id, response.run_name
            );
        }

        return Ok(());
    }

    // Existing --array mode
    if let Some(array_spec) = &add_args.array {
        let task_ids = parse_array_spec(array_spec)?;

        // Generate group_id if max_concurrent is specified
        let group_id = if add_args.max_concurrent.is_some() {
            Some(uuid::Uuid::new_v4())
        } else {
            None
        };

        // Dry-run mode for array jobs
        if add_args.dry_run {
            println!("Would submit {} array job(s):", task_ids.len());
            for (idx, task_id) in task_ids.iter().enumerate() {
                let job =
                    build_job(&add_args, Some(*task_id), &client, stdin_content.as_ref()).await?;

                let cmd = if let Some(c) = &job.command {
                    c.to_string()
                } else if let Some(s) = &job.script {
                    s.to_string_lossy().to_string()
                } else {
                    String::new()
                };
                println!(
                    "  [{}] {} (GPUs: {}, task_id: {})",
                    idx + 1,
                    cmd,
                    job.gpus,
                    task_id
                );
            }
            return Ok(());
        }

        // Build all array jobs first
        let mut jobs = Vec::with_capacity(task_ids.len());
        for task_id in task_ids {
            let mut job =
                build_job(&add_args, Some(task_id), &client, stdin_content.as_ref()).await?;
            // Validate project
            validate_project(&mut job, config)?;
            // Assign group_id and max_concurrent if needed
            job.group_id = group_id;
            job.max_concurrent = add_args.max_concurrent;
            jobs.push(job);
        }

        // Submit in batch
        let responses = client
            .add_jobs(jobs)
            .await
            .context("Failed to add batch jobs")?;

        // Show group_id if jobs are part of a group
        if let Some(ref gid) = group_id {
            println!(
                "Submitted {} batch jobs with group_id: {}",
                responses.len(),
                gid
            );
            println!(
                "  (You can update the limit with: gctl set-limit {} <N>)",
                responses[0].id
            );
        }

        for response in responses {
            println!(
                "Submitted batch job {} ({})",
                response.id, response.run_name
            );
        }
        return Ok(());
    }

    // Dry-run for non-param, non-array jobs
    if add_args.dry_run {
        let job = build_job(&add_args, None, &client, stdin_content.as_ref()).await?;
        println!("Would submit 1 batch job:");
        let cmd = if let Some(c) = &job.command {
            c.to_string()
        } else if let Some(s) = &job.script {
            s.to_string_lossy().to_string()
        } else {
            String::new()
        };
        println!("  [1] {} (GPUs: {})", cmd, job.gpus);
        return Ok(());
    }

    // Single job submission (existing logic)
    let mut job = build_job(&add_args, None, &client, stdin_content.as_ref()).await?;
    validate_project(&mut job, config)?;
    let response = client.add_job(job).await.context("Failed to add job")?;
    println!(
        "Submitted batch job {} ({})",
        response.id, response.run_name
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_job_notifications_defaults_terminal_events() {
        let args = cli::AddArgs {
            script_or_command: vec!["python".to_string(), "train.py".to_string()],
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
            notify_email: vec!["alice@example.com".to_string()],
            notify_on: vec![],
        };

        let notifications = resolve_job_notifications(&args, None).unwrap();

        assert_eq!(notifications.emails.len(), 1);
        assert_eq!(notifications.emails[0].as_str(), "alice@example.com");
        assert_eq!(
            notifications
                .events
                .iter()
                .map(|event| event.as_str())
                .collect::<Vec<_>>(),
            vec![
                "job_completed",
                "job_failed",
                "job_timeout",
                "job_cancelled"
            ]
        );
    }

    #[test]
    fn parse_script_content_supports_notification_directives() {
        let args = parse_script_content_for_args(
            r#"#!/bin/bash
# GFLOW --notify-email=alice@example.com
# GFLOW --notify-email=ops@example.com
# GFLOW --notify-on=job_failed,job_timeout
python train.py
"#,
        )
        .unwrap();

        assert_eq!(
            args.notify_email,
            vec![
                "alice@example.com".to_string(),
                "ops@example.com".to_string()
            ]
        );
        assert_eq!(
            args.notify_on,
            vec!["job_failed".to_string(), "job_timeout".to_string()]
        );
    }
}
