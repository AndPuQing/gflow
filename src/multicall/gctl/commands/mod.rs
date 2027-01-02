use anyhow::Result;
use clap::CommandFactory;
use gflow::client::Client;
use gflow::config::Config;

pub mod gpu_process;
pub mod quota;
pub mod reserve_cancel;
pub mod reserve_create;
pub mod reserve_get;
pub mod reserve_list;
pub mod set_gpus;
pub mod set_group_max_concurrency;
pub mod show_gpus;

use super::cli;

pub async fn handle_commands(
    client: &Client,
    config: &Config,
    command: cli::Commands,
) -> Result<()> {
    #[cfg(target_os = "linux")]
    use crate::multicall::shared::{self, ChangeMember, Role};
    match command {
        #[cfg(target_os = "linux")]
        cli::Commands::Members | cli::Commands::Approve { .. } | cli::Commands::Revoke { .. } => {
            let change = match command {
                cli::Commands::Approve { user, admin } => Some(ChangeMember {
                    uid: shared::user_id(&user)?,
                    role: Some(if admin { Role::Admin } else { Role::Member }),
                }),
                cli::Commands::Revoke { user } => Some(ChangeMember {
                    uid: shared::user_id(&user)?,
                    role: None,
                }),
                _ => None,
            };
            let roles: std::collections::BTreeMap<u32, Role> =
                client.manage_queue(shared::MEMBERS, &change).await?;
            for (id, role) in roles {
                println!("{}\t{}\t{:?}", shared::username(id), id, role);
            }
        }
        #[cfg(target_os = "linux")]
        cli::Commands::Reclaim { job_id } => {
            client
                .manage_queue::<()>(&format!("/queue/reclaim/{job_id}"), &())
                .await?;
            println!("Released the detached lease for job {job_id}. Its exit status is unknown.");
        }
        cli::Commands::SetGpus { gpu_spec } => {
            set_gpus::handle_set_gpus(client, &gpu_spec).await?;
        }
        cli::Commands::ShowGpus => {
            show_gpus::handle_show_gpus(client).await?;
        }
        cli::Commands::GpuProcess { command } => match command {
            cli::GpuProcessCommands::Ignore { gpu, pid } => {
                gpu_process::handle_ignore_gpu_process(client, gpu, pid).await?;
            }
            cli::GpuProcessCommands::Unignore { gpu, pid } => {
                gpu_process::handle_unignore_gpu_process(client, gpu, pid).await?;
            }
            cli::GpuProcessCommands::List => {
                gpu_process::handle_list_gpu_processes(client).await?;
            }
        },
        cli::Commands::SetLimit {
            job_or_group_id,
            limit,
        } => {
            set_group_max_concurrency::handle_set_group_max_concurrency(
                client,
                &job_or_group_id,
                limit,
            )
            .await?;
        }
        cli::Commands::Reserve { command } => match command {
            cli::ReserveCommands::Create {
                user,
                gpus,
                gpu_spec,
                start,
                duration,
                timezone,
            } => {
                reserve_create::handle_reserve_create(
                    client,
                    config,
                    reserve_create::ReserveCreateParams {
                        user: &user,
                        gpus: gpus.as_ref().copied(),
                        gpu_spec: gpu_spec.as_deref(),
                        start: &start,
                        duration: &duration,
                        timezone: timezone.as_deref(),
                    },
                )
                .await?;
            }
            cli::ReserveCommands::List {
                user,
                status,
                active,
                timeline,
                range,
                from,
                to,
            } => {
                reserve_list::handle_reserve_list(
                    client,
                    config,
                    user,
                    status,
                    active,
                    timeline,
                    reserve_list::TimelineRangeOpts { range, from, to },
                )
                .await?;
            }
            cli::ReserveCommands::Get { id } => {
                reserve_get::handle_reserve_get(client, config, id).await?;
            }
            cli::ReserveCommands::Cancel { id } => {
                reserve_cancel::handle_reserve_cancel(client, id).await?;
            }
        },
        cli::Commands::Quota { command } => match command {
            cli::QuotaCommands::List => {
                quota::handle_quota_list(client).await?;
            }
            cli::QuotaCommands::Set {
                user,
                project,
                default_user,
                default_project,
                max_running_jobs,
                max_running_gpus,
                max_queued_jobs,
            } => {
                quota::handle_quota_set(
                    client,
                    user,
                    project,
                    default_user,
                    default_project,
                    max_running_jobs,
                    max_running_gpus,
                    max_queued_jobs,
                )
                .await?;
            }
            cli::QuotaCommands::Remove {
                user,
                project,
                default_user,
                default_project,
            } => {
                quota::handle_quota_remove(client, user, project, default_user, default_project)
                    .await?;
            }
        },
        cli::Commands::Completion { shell } => {
            crate::multicall::completion::handle_completion(shell, cli::GCtl::command(), "gctl")?;
        }
    }

    Ok(())
}
