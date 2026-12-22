//! Job rooms over one FastEnv server and its operator socket.

use std::path::PathBuf;
use std::sync::Arc;

use melt_flow::run_port::CommandJobError;
use melt_runtime::forge_jobs::{ForgeJobVolumes, ForgeVolumes, MountDirs, VolumeBudget};
use melt_runtime::native_job::{GrantError, JobGrantClient, NativeJobs, SourceMount};

use crate::{JobRoom, JobRooms};

/// The organization's compile store, which every step may read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreVolume {
    pub mount: SourceMount,
    /// The one job that may write it.
    pub warm_job: String,
    pub budget: VolumeBudget,
}

/// Registers each job's volumes and issues each job's token through the operator socket. The FastEnv operator's
/// controller record decides what this principal may do: the job prefix, the volume prefix and the limits.
pub struct OperatorRooms {
    pub socket: PathBuf,
    pub operator_socket: PathBuf,
    pub principal: String,
    pub deployment: String,
    /// One name for this installation, kept over restarts: a repeated request is recognized by it.
    pub session: String,
    /// Where job tokens are written, each readable by this user only.
    pub token_dir: PathBuf,
    /// How long a token lasts. It must outlast the longest step.
    pub token_secs: u64,
    pub store: StoreVolume,
    /// The start of every build volume's name.
    pub build_volume_prefix: String,
    /// Where a job sees its build folder.
    pub build_path: String,
    pub build_budget: VolumeBudget,
    /// The registered source volume of every step, and its host folder. The caller fills it before the flow starts.
    pub source: Option<(SourceMount, PathBuf)>,
    /// The organizations this host serves. More than one is refused.
    pub organizations_on_host: usize,
}

impl OperatorRooms {
    fn client(&self) -> JobGrantClient {
        JobGrantClient::new(&self.operator_socket, &self.principal)
    }

    fn build(&self, job: &str) -> SourceMount {
        SourceMount {
            volume: format!("{}{job}", self.build_volume_prefix),
            path: self.build_path.clone(),
        }
    }

    fn token_file(&self, job: &str) -> PathBuf {
        self.token_dir.join(format!("{job}.token"))
    }
}

impl JobRooms for OperatorRooms {
    fn connect(&self, job: &str, volumes: &[String]) -> Result<Arc<NativeJobs>, CommandJobError> {
        let token = self.token_file(job);
        self.client()
            .grant_with_volumes(job, self.token_secs, volumes, &token)
            .map_err(from_grant)?;
        NativeJobs::connect(&self.socket, &token, &self.deployment, &self.session)
            .map(Arc::new)
            .map_err(CommandJobError::Unavailable)
    }

    fn open(&self, job: &str) -> Result<JobRoom, CommandJobError> {
        let client = self.client();
        let volumes = ForgeVolumes::new(&client, &self.deployment);
        let store = volumes
            .register_store(&self.store.mount, &self.store.warm_job, self.store.budget)
            .map_err(from_grant)?;
        let mount = self.build(job);
        let build = match volumes.register_build(&mount, job, self.build_budget) {
            Ok(made) => Some(made),
            // A crash left a volume of this name. An unheld one is replaced, so the job starts with an empty folder. The
            // server refuses to delete one this job already holds, and then the job goes on with it and has no read
            // record. A name the server never allowed is refused again when the job's token is asked for.
            Err(GrantError::Refused(_)) => match volumes.release_build(&mount) {
                Ok(()) => Some(
                    volumes
                        .register_build(&mount, job, self.build_budget)
                        .map_err(from_grant)?,
                ),
                Err(GrantError::Refused(_)) => None,
                Err(e) => return Err(from_grant(e)),
            },
            Err(e) => return Err(from_grant(e)),
        };
        let dirs = self
            .source
            .as_ref()
            .zip(build)
            .map(|((_, dir), build)| MountDirs {
                source: dir.clone(),
                store: store.data_dir,
                build: build.data_dir,
                output: None,
            });
        Ok(JobRoom {
            volumes: ForgeJobVolumes {
                store: self.store.mount.clone(),
                build: mount,
                organizations_on_host: self.organizations_on_host,
            },
            source: self.source.as_ref().map(|(mount, _)| mount.clone()),
            dirs,
        })
    }

    fn close(&self, job: &str) {
        let client = self.client();
        // Each may already be gone, and a volume that stays is refused to the next job by its scope.
        let _ = ForgeVolumes::new(&client, &self.deployment).release_build(&self.build(job));
        let _ = client.revoke(job);
        let _ = std::fs::remove_file(self.token_file(job));
    }
}

fn from_grant(e: GrantError) -> CommandJobError {
    match e {
        GrantError::Refused(m) => CommandJobError::Unsupported(m),
        GrantError::Unavailable(m) => CommandJobError::Unavailable(m),
    }
}
