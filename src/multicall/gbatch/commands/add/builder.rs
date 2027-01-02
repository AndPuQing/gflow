use super::script::{
    parse_script_content_for_args, parse_script_for_args, save_stdin_to_temp_file,
    substitute_template,
};
use super::validation::{
    parse_dependency_list, resolve_dependency, resolve_job_notifications, resolve_project,
    validate_shared_requires_gpu_memory,
};
use crate::multicall::gbatch::cli;
use anyhow::{Context, Result};
use gflow::client::Client;
use gflow::core::job::{Job, JobNotifications};
use std::{collections::HashMap, env, path::PathBuf};

/// Detects the currently active conda environment from the environment variables
pub(super) fn detect_current_conda_env() -> Option<String> {
    env::var("CONDA_DEFAULT_ENV")
        .ok()
        .filter(|env_name| !env_name.is_empty())
}

pub(super) async fn build_job(
    args: &cli::AddArgs,
    task_id: Option<u32>,
    client: &Client,
    stdin_content: Option<&String>,
) -> Result<Job> {
    let mut builder = Job::builder().off_hours(args.off_hours);
    let run_dir = std::env::current_dir().context("Failed to get current directory")?;
    builder = builder.run_dir(run_dir);
    builder = builder.task_id(task_id);

    // Get the username of the submitter
    let username = client.current_username();
    builder = builder.submitted_by(username);

    // Set custom run name if provided
    builder = builder.run_name(args.name.clone());

    // Parse time limit if provided
    let time_limit = if let Some(time_str) = &args.time {
        Some(gflow::utils::parse_time_limit(time_str)?)
    } else {
        None
    };

    // Parse memory limit if provided
    let memory_limit_mb = if let Some(memory_str) = &args.memory {
        Some(gflow::utils::parse_memory_limit(memory_str)?)
    } else {
        None
    };

    let gpu_memory_limit_mb = if let Some(memory_str) = &args.gpu_memory {
        Some(gflow::utils::parse_memory_limit(memory_str)?)
    } else {
        None
    };

    // Parse scheduled begin time if provided
    let scheduled_at = if let Some(begin_str) = &args.begin {
        Some(gflow::utils::parse_begin_time(begin_str)?)
    } else {
        None
    };

    // Handle dependencies (mutually exclusive via clap)
    let (depends_on_ids, dependency_mode) = if let Some(ref deps_all) = args.depends_on_all {
        let ids = parse_dependency_list(deps_all, client).await?;
        (ids, Some(gflow::core::job::DependencyMode::All))
    } else if let Some(ref deps_any) = args.depends_on_any {
        let ids = parse_dependency_list(deps_any, client).await?;
        (ids, Some(gflow::core::job::DependencyMode::Any))
    } else if args.depends_on.is_some() {
        // Legacy single dependency
        let dep_id = resolve_dependency(args.depends_on.as_deref(), client).await?;
        if let Some(id) = dep_id {
            (vec![id], Some(gflow::core::job::DependencyMode::All))
        } else {
            (vec![], None)
        }
    } else {
        (vec![], None)
    };

    if depends_on_ids.len() == 1 {
        builder = builder.depends_on(Some(depends_on_ids[0]));
    }
    builder = builder.depends_on_ids(depends_on_ids);
    builder = builder.dependency_mode(dependency_mode);
    builder = builder.auto_cancel_on_dependency_failure(!args.no_auto_cancel);
    builder = builder.max_retries(args.max_retries.unwrap_or(0));
    builder = builder.notifications(JobNotifications::default());

    if let Some(content) = stdin_content {
        let script_args = parse_script_content_for_args(content)?;
        builder = if client.is_shared() {
            builder.command(content.as_str())
        } else {
            builder.script(save_stdin_to_temp_file(content)?)
        };
        builder = builder.gpus(args.gpus.or(script_args.gpus).unwrap_or(0));
        builder = builder.shared(args.shared || script_args.shared);
        builder = builder.off_hours(args.off_hours || script_args.off_hours);
        builder = builder.priority(args.priority.or(script_args.priority).unwrap_or(10));
        builder = builder.project(resolve_project(args, Some(&script_args)));
        builder = builder.notifications(resolve_job_notifications(args, Some(&script_args))?);
        builder = builder.conda_env(args.conda_env.clone().or(script_args.conda_env));

        // CLI time limit takes precedence over script time limit
        let final_time_limit = if time_limit.is_some() {
            time_limit
        } else if let Some(script_time_str) = &script_args.time {
            Some(gflow::utils::parse_time_limit(script_time_str)?)
        } else {
            None
        };
        builder = builder.time_limit(final_time_limit);

        // CLI memory limit takes precedence over script memory limit
        let final_memory_limit = if memory_limit_mb.is_some() {
            memory_limit_mb
        } else if let Some(script_memory_str) = &script_args.memory {
            Some(gflow::utils::parse_memory_limit(script_memory_str)?)
        } else {
            None
        };
        builder = builder.memory_limit_mb(final_memory_limit);

        let final_gpu_memory_limit = if gpu_memory_limit_mb.is_some() {
            gpu_memory_limit_mb
        } else if let Some(script_gpu_memory_str) = &script_args.gpu_memory {
            Some(gflow::utils::parse_memory_limit(script_gpu_memory_str)?)
        } else {
            None
        };
        builder = builder.gpu_memory_limit_mb(final_gpu_memory_limit);

        // CLI begin time takes precedence over script begin time
        let final_scheduled_at = if scheduled_at.is_some() {
            scheduled_at
        } else if let Some(script_begin) = &script_args.begin {
            Some(gflow::utils::parse_begin_time(script_begin)?)
        } else {
            None
        };
        builder = builder.scheduled_at(final_scheduled_at);
    } else {
        // Determine if it's a script or command
        let is_script =
            args.script_or_command.len() == 1 && PathBuf::from(&args.script_or_command[0]).exists();

        if is_script {
            // Script mode
            let script_path = make_absolute_path(PathBuf::from(&args.script_or_command[0]))?;
            let script_args = parse_script_for_args(&script_path)?;

            builder = builder.script(script_path);
            builder = builder.gpus(args.gpus.or(script_args.gpus).unwrap_or(0));
            builder = builder.shared(args.shared || script_args.shared);
            builder = builder.off_hours(args.off_hours || script_args.off_hours);
            builder = builder.priority(args.priority.or(script_args.priority).unwrap_or(10));
            builder = builder.notifications(resolve_job_notifications(args, Some(&script_args))?);
            builder = builder.conda_env(args.conda_env.clone().or(script_args.conda_env));

            // CLI project takes precedence over script project
            let final_project = args.project.clone().or(script_args.project);
            builder = builder.project(final_project);

            // CLI time limit takes precedence over script time limit
            let final_time_limit = if time_limit.is_some() {
                time_limit
            } else if let Some(script_time_str) = &script_args.time {
                Some(gflow::utils::parse_time_limit(script_time_str)?)
            } else {
                None
            };
            builder = builder.time_limit(final_time_limit);

            // CLI memory limit takes precedence over script memory limit
            let final_memory_limit = if memory_limit_mb.is_some() {
                memory_limit_mb
            } else if let Some(script_memory_str) = &script_args.memory {
                Some(gflow::utils::parse_memory_limit(script_memory_str)?)
            } else {
                None
            };
            builder = builder.memory_limit_mb(final_memory_limit);

            let final_gpu_memory_limit = if gpu_memory_limit_mb.is_some() {
                gpu_memory_limit_mb
            } else if let Some(script_gpu_memory_str) = &script_args.gpu_memory {
                Some(gflow::utils::parse_memory_limit(script_gpu_memory_str)?)
            } else {
                None
            };
            builder = builder.gpu_memory_limit_mb(final_gpu_memory_limit);

            // CLI begin time takes precedence over script begin time
            let final_scheduled_at = if scheduled_at.is_some() {
                scheduled_at
            } else if let Some(script_begin) = &script_args.begin {
                Some(gflow::utils::parse_begin_time(script_begin)?)
            } else {
                None
            };
            builder = builder.scheduled_at(final_scheduled_at);
        } else {
            // Command mode
            let command = args
                .script_or_command
                .iter()
                .map(|arg| shell_escape::escape(arg.into()))
                .collect::<Vec<_>>()
                .join(" ");
            builder = builder.command(command);
            builder = builder.gpus(args.gpus.unwrap_or(0));
            builder = builder.shared(args.shared);
            builder = builder.priority(args.priority.unwrap_or(10));

            // Auto-detect conda environment if not specified
            let conda_env = args.conda_env.clone().or_else(detect_current_conda_env);
            builder = builder.conda_env(conda_env);
            builder = builder.project(resolve_project(args, None));
            builder = builder.notifications(resolve_job_notifications(args, None)?);

            builder = builder.time_limit(time_limit);
            builder = builder.memory_limit_mb(memory_limit_mb);
            builder = builder.gpu_memory_limit_mb(gpu_memory_limit_mb);
            builder = builder.scheduled_at(scheduled_at);
        }
    }

    // Set auto-close tmux flag
    builder = builder.auto_close_tmux(args.auto_close);

    let mut job = builder.build();
    if client.is_shared() && stdin_content.is_none() && job.command.is_some() {
        job.shared = Some(Box::new(gflow::core::job::SharedJob {
            argv: args.script_or_command.clone(),
            ..Default::default()
        }));
    }
    validate_shared_requires_gpu_memory(&job)?;
    Ok(job)
}

pub(super) async fn build_job_with_params(
    args: &cli::AddArgs,
    parameters: &HashMap<String, String>,
    client: &Client,
    stdin_content: Option<&String>,
) -> Result<Job> {
    let mut builder = Job::builder().off_hours(args.off_hours);
    let run_dir = std::env::current_dir().context("Failed to get current directory")?;
    builder = builder.run_dir(run_dir);
    // Parameters are for array-like submissions but without task_id
    builder = builder.task_id(None);

    // Get the username of the submitter
    let username = client.current_username();
    builder = builder.submitted_by(username);

    // Apply name template if provided, otherwise use custom name if provided
    let run_name = if let Some(ref template) = args.name_template {
        Some(substitute_template(template, parameters))
    } else {
        args.name.clone()
    };

    builder = builder.run_name(run_name);
    // Move parameters into the builder (after template substitution is done)
    builder = builder.parameters(parameters.clone());

    // Parse time limit if provided
    let time_limit = if let Some(time_str) = &args.time {
        Some(gflow::utils::parse_time_limit(time_str)?)
    } else {
        None
    };

    // Parse memory limit if provided
    let memory_limit_mb = if let Some(memory_str) = &args.memory {
        Some(gflow::utils::parse_memory_limit(memory_str)?)
    } else {
        None
    };

    let gpu_memory_limit_mb = if let Some(memory_str) = &args.gpu_memory {
        Some(gflow::utils::parse_memory_limit(memory_str)?)
    } else {
        None
    };

    // Parse scheduled begin time if provided
    let scheduled_at = if let Some(begin_str) = &args.begin {
        Some(gflow::utils::parse_begin_time(begin_str)?)
    } else {
        None
    };

    // Handle dependencies (mutually exclusive via clap)
    let (depends_on_ids, dependency_mode) = if let Some(ref deps_all) = args.depends_on_all {
        let ids = parse_dependency_list(deps_all, client).await?;
        (ids, Some(gflow::core::job::DependencyMode::All))
    } else if let Some(ref deps_any) = args.depends_on_any {
        let ids = parse_dependency_list(deps_any, client).await?;
        (ids, Some(gflow::core::job::DependencyMode::Any))
    } else if args.depends_on.is_some() {
        // Legacy single dependency
        let dep_id = resolve_dependency(args.depends_on.as_deref(), client).await?;
        if let Some(id) = dep_id {
            (vec![id], Some(gflow::core::job::DependencyMode::All))
        } else {
            (vec![], None)
        }
    } else {
        (vec![], None)
    };

    if depends_on_ids.len() == 1 {
        builder = builder.depends_on(Some(depends_on_ids[0]));
    }
    builder = builder.depends_on_ids(depends_on_ids);
    builder = builder.dependency_mode(dependency_mode);
    builder = builder.auto_cancel_on_dependency_failure(!args.no_auto_cancel);
    builder = builder.max_retries(args.max_retries.unwrap_or(0));
    builder = builder.notifications(JobNotifications::default());

    if let Some(content) = stdin_content {
        let script_args = parse_script_content_for_args(content)?;
        builder = if client.is_shared() {
            builder.command(content.as_str())
        } else {
            builder.script(save_stdin_to_temp_file(content)?)
        };
        builder = builder.gpus(args.gpus.or(script_args.gpus).unwrap_or(0));
        builder = builder.shared(args.shared || script_args.shared);
        builder = builder.off_hours(args.off_hours || script_args.off_hours);
        builder = builder.priority(args.priority.or(script_args.priority).unwrap_or(10));
        builder = builder.project(resolve_project(args, Some(&script_args)));
        builder = builder.notifications(resolve_job_notifications(args, Some(&script_args))?);
        builder = builder.conda_env(args.conda_env.clone().or(script_args.conda_env));

        // CLI time limit takes precedence over script time limit
        let final_time_limit = if time_limit.is_some() {
            time_limit
        } else if let Some(script_time_str) = &script_args.time {
            Some(gflow::utils::parse_time_limit(script_time_str)?)
        } else {
            None
        };
        builder = builder.time_limit(final_time_limit);

        // CLI memory limit takes precedence over script memory limit
        let final_memory_limit = if memory_limit_mb.is_some() {
            memory_limit_mb
        } else if let Some(script_memory_str) = &script_args.memory {
            Some(gflow::utils::parse_memory_limit(script_memory_str)?)
        } else {
            None
        };
        builder = builder.memory_limit_mb(final_memory_limit);

        let final_gpu_memory_limit = if gpu_memory_limit_mb.is_some() {
            gpu_memory_limit_mb
        } else if let Some(script_gpu_memory_str) = &script_args.gpu_memory {
            Some(gflow::utils::parse_memory_limit(script_gpu_memory_str)?)
        } else {
            None
        };
        builder = builder.gpu_memory_limit_mb(final_gpu_memory_limit);

        // CLI begin time takes precedence over script begin time
        let final_scheduled_at = if scheduled_at.is_some() {
            scheduled_at
        } else if let Some(script_begin) = &script_args.begin {
            Some(gflow::utils::parse_begin_time(script_begin)?)
        } else {
            None
        };
        builder = builder.scheduled_at(final_scheduled_at);
    } else {
        // Determine if it's a script or command
        let is_script =
            args.script_or_command.len() == 1 && PathBuf::from(&args.script_or_command[0]).exists();

        if is_script {
            // Script mode
            let script_path = make_absolute_path(PathBuf::from(&args.script_or_command[0]))?;
            let script_args = parse_script_for_args(&script_path)?;

            builder = builder.script(script_path);
            builder = builder.gpus(args.gpus.or(script_args.gpus).unwrap_or(0));
            builder = builder.shared(args.shared || script_args.shared);
            builder = builder.off_hours(args.off_hours || script_args.off_hours);
            builder = builder.priority(args.priority.or(script_args.priority).unwrap_or(10));
            builder = builder.notifications(resolve_job_notifications(args, Some(&script_args))?);
            builder = builder.conda_env(args.conda_env.clone().or(script_args.conda_env));

            // CLI project takes precedence over script project
            let final_project = args.project.clone().or(script_args.project);
            builder = builder.project(final_project);

            // CLI time limit takes precedence over script time limit
            let final_time_limit = if time_limit.is_some() {
                time_limit
            } else if let Some(script_time_str) = &script_args.time {
                Some(gflow::utils::parse_time_limit(script_time_str)?)
            } else {
                None
            };
            builder = builder.time_limit(final_time_limit);

            // CLI memory limit takes precedence over script memory limit
            let final_memory_limit = if memory_limit_mb.is_some() {
                memory_limit_mb
            } else if let Some(script_memory_str) = &script_args.memory {
                Some(gflow::utils::parse_memory_limit(script_memory_str)?)
            } else {
                None
            };
            builder = builder.memory_limit_mb(final_memory_limit);

            let final_gpu_memory_limit = if gpu_memory_limit_mb.is_some() {
                gpu_memory_limit_mb
            } else if let Some(script_gpu_memory_str) = &script_args.gpu_memory {
                Some(gflow::utils::parse_memory_limit(script_gpu_memory_str)?)
            } else {
                None
            };
            builder = builder.gpu_memory_limit_mb(final_gpu_memory_limit);

            // CLI begin time takes precedence over script begin time
            let final_scheduled_at = if scheduled_at.is_some() {
                scheduled_at
            } else if let Some(script_begin) = &script_args.begin {
                Some(gflow::utils::parse_begin_time(script_begin)?)
            } else {
                None
            };
            builder = builder.scheduled_at(final_scheduled_at);
        } else {
            // Command mode
            let command = args
                .script_or_command
                .iter()
                .map(|arg| shell_escape::escape(arg.into()))
                .collect::<Vec<_>>()
                .join(" ");
            builder = builder.command(command);
            builder = builder.gpus(args.gpus.unwrap_or(0));
            builder = builder.shared(args.shared);
            builder = builder.priority(args.priority.unwrap_or(10));

            // Auto-detect conda environment if not specified
            let conda_env = args.conda_env.clone().or_else(detect_current_conda_env);
            builder = builder.conda_env(conda_env);
            builder = builder.project(resolve_project(args, None));
            builder = builder.notifications(resolve_job_notifications(args, None)?);

            builder = builder.time_limit(time_limit);
            builder = builder.memory_limit_mb(memory_limit_mb);
            builder = builder.gpu_memory_limit_mb(gpu_memory_limit_mb);
            builder = builder.scheduled_at(scheduled_at);
        }
    }

    // Set auto-close tmux flag
    builder = builder.auto_close_tmux(args.auto_close);

    let mut job = builder.build();
    if client.is_shared() && stdin_content.is_none() && job.command.is_some() {
        job.shared = Some(Box::new(gflow::core::job::SharedJob {
            argv: args.script_or_command.clone(),
            ..Default::default()
        }));
    }
    validate_shared_requires_gpu_memory(&job)?;
    Ok(job)
}

pub(super) fn make_absolute_path(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        std::env::current_dir()
            .map(|pwd| pwd.join(path))
            .context("Failed to get current directory")
    }
}
