// supervisor.rs — park and resume on `OrgVmSupervisor`. Compiled only with `vm-snapshot`.
//
// This file is a child module of `org_vm` (see the one `#[path]` line there), so it reaches the
// supervisor's private lifecycle helpers without any change to the default code. It adds methods
// only. Nothing in the default boot, stop or adopt path calls it.
//
// The VMM contract this prototype defines, and a stand-in implements:
//   - The VMM keeps its guest memory in the file `snapshot/live/vm.mem` (file-backed memory).
//   - To load a snapshot it is started, by the same launcher, with `snapshot/restore/vm.mem`
//     present, and it consumes (moves) that file before it answers on its vsock.
// A real Firecracker would be driven through `PUT /snapshot/create` and `PUT /snapshot/load` on
// its API socket instead. That is not implemented and not observed (separate evidence tier).

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::{
    is_alive, live_identity, load_state, lock, persist_state, reap, remove_sockets, signal, OrgId,
    OrgLayout, OrgVmError, OrgVmState, OrgVmSupervisor, Phase,
};
use crate::vm_snapshot::store::{ChunkStore, Manifest};
use crate::vm_snapshot::{SnapshotError, SnapshotProfile};

const MEM_PART: &str = "memory";
const DISK_PART: &str = "volume";

/// Where a parked org's snapshot lives, all inside the org's own 0700 directory.
#[derive(Debug, Clone)]
pub struct SnapshotLayout {
    pub dir: PathBuf,
    pub chunks: PathBuf,
    pub manifests: PathBuf,
    /// The guest memory file the VMM keeps while it runs.
    pub live_mem: PathBuf,
    /// The memory file a VMM is asked to load at start. It consumes it.
    pub restore_mem: PathBuf,
}

impl SnapshotLayout {
    pub fn new(l: &OrgLayout) -> Self {
        let dir = l.org_dir.join("snapshot");
        Self {
            chunks: dir.join("chunks"),
            manifests: dir.join("manifests"),
            live_mem: dir.join("live").join("vm.mem"),
            restore_mem: dir.join("restore").join("vm.mem"),
            dir,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParkReport {
    pub generation: u64,
    pub bytes: u64,
    pub new_chunks: u64,
    pub reused_chunks: u64,
    pub elapsed: Duration,
}

#[derive(Debug, Clone)]
pub struct ResumeReport {
    /// The generation the resumed VMM runs as.
    pub generation: u64,
    /// Time to verify and restore the parts from the store.
    pub restore_elapsed: Duration,
    /// Total time, from the call to a VMM that has loaded the snapshot and answers on its vsock.
    pub total_elapsed: Duration,
}

fn manifest_name(generation: u64) -> String {
    format!("g{generation}")
}

impl OrgVmSupervisor {
    pub fn snapshot_layout(&self, org: &OrgId) -> SnapshotLayout {
        SnapshotLayout::new(&self.layout(org))
    }

    fn open_snapshot_store(
        &self,
        org: &OrgId,
        st: &OrgVmState,
    ) -> Result<ChunkStore, SnapshotError> {
        let sl = self.snapshot_layout(org);
        ChunkStore::open(&sl.chunks, &st.org, &st.canary)
    }

    /// Park a running org VM: pause it, store its memory and its volume as deduplicated chunks,
    /// then stop it. Refused by name when the profile flag is unset. When the capture fails the
    /// VM is resumed where it stood and nothing is recorded.
    pub fn park(&self, org: &str, profile: &SnapshotProfile) -> Result<ParkReport> {
        profile.require()?;
        let started = Instant::now();
        let org = OrgId::new(org)?;
        let l = self.layout(&org);
        if !l.state.exists() {
            return Err(OrgVmError::NotProvisioned {
                org: org.as_str().to_string(),
            }
            .into());
        }
        let _lock = lock(&l)?;
        let mut st = load_state(&l)?;
        let Some(id) = live_identity(&st, &self.tag) else {
            return Err(SnapshotError::NotRunning { org: st.org }.into());
        };
        let sl = self.snapshot_layout(&org);
        if !sl.live_mem.exists() {
            return Err(SnapshotError::VmmCannotSnapshot(sl.live_mem.display().to_string()).into());
        }
        let store = self.open_snapshot_store(&org, &st)?;

        // Pause so that memory and volume are one consistent cut.
        signal(id.pid, libc::SIGSTOP);
        let captured = (|| -> Result<(Manifest, u64, u64), SnapshotError> {
            let mut parts = Vec::new();
            let (mut new, mut reused) = (0, 0);
            for (name, path) in [(MEM_PART, &sl.live_mem), (DISK_PART, &l.volume)] {
                let mut f = crate::vm_snapshot::store::open_nofollow(path)
                    .map_err(|e| SnapshotError::io(name, e))?;
                let (part, n, r) = store.ingest(name, &mut f)?;
                parts.push(part);
                new += n;
                reused += r;
            }
            let m = Manifest::new(&st.org, &st.canary, st.generation, parts);
            m.write(&sl.manifests, &manifest_name(st.generation))?;
            Ok((m, new, reused))
        })();
        let (m, new_chunks, reused_chunks) = match captured {
            Ok(v) => v,
            Err(e) => {
                signal(id.pid, libc::SIGCONT);
                return Err(e.into());
            }
        };

        // The state is in the store. Discard the paused VMM, as Firecracker's flow does.
        signal(id.pid, libc::SIGKILL);
        let hard = Instant::now() + Duration::from_secs(5);
        while is_alive(&id) && Instant::now() < hard {
            reap(id.pid);
            thread::sleep(Duration::from_millis(10));
        }
        if is_alive(&id) {
            // Never record a stopped org while its VMM lives. The snapshot is kept for the retry.
            return Err(
                SnapshotError::Io("the paused VMM did not exit after SIGKILL".into()).into(),
            );
        }
        remove_sockets(&l);
        let _ = fs::remove_file(&sl.live_mem);
        st.phase = Phase::Stopped;
        st.vmm = None;
        persist_state(&l, &st)?;
        Ok(ParkReport {
            generation: m.generation,
            bytes: m.parts.iter().map(|p| p.len).sum(),
            new_chunks,
            reused_chunks,
            elapsed: started.elapsed(),
        })
    }

    /// Resume a parked org VM from its snapshot as the next generation. Every refusal happens
    /// before the VMM starts, or stops the VMM again, and none falls back to a cold boot: a
    /// missing snapshot, a foreign manifest or store, a missing or damaged chunk, or a VMM that
    /// did not load the restored memory.
    pub fn resume(
        &self,
        org: &str,
        profile: &SnapshotProfile,
    ) -> Result<(OrgVmState, ResumeReport)> {
        profile.require()?;
        let started = Instant::now();
        let org = OrgId::new(org)?;
        let l = self.layout(&org);
        if !l.state.exists() {
            return Err(OrgVmError::NotProvisioned {
                org: org.as_str().to_string(),
            }
            .into());
        }
        let missing = (self.cfg.prerequisites)();
        if !missing.is_empty() {
            return Err(OrgVmError::PrerequisitesMissing(missing).into());
        }
        let sl = self.snapshot_layout(&org);
        {
            let _lock = lock(&l)?;
            let st = load_state(&l)?;
            if st.phase != Phase::Stopped {
                return Err(SnapshotError::NoSnapshot { org: st.org }.into());
            }
            let m = Manifest::read(
                &sl.manifests,
                &manifest_name(st.generation),
                &st.org,
                &st.canary,
            )?;
            if m.generation != st.generation {
                return Err(SnapshotError::ManifestInvalid.into());
            }
            let store = self.open_snapshot_store(&org, &st)?;
            self.restore_parts(&l, &sl, &store, &m)?;
        }
        let restore_elapsed = started.elapsed();

        // The restored files are in place. Start the VMM as the next generation.
        let st = match self.boot(org.as_str()) {
            Ok(st) => st,
            Err(e) => {
                let _ = fs::remove_file(&sl.restore_mem);
                return Err(e);
            }
        };
        if sl.restore_mem.exists() {
            // The VMM started without loading the snapshot: that is a cold boot. Refuse it.
            let _ = self.stop(org.as_str(), st.generation);
            let _ = fs::remove_file(&sl.restore_mem);
            return Err(SnapshotError::NotLoaded.into());
        }
        Ok((
            st.clone(),
            ResumeReport {
                generation: st.generation,
                restore_elapsed,
                total_elapsed: started.elapsed(),
            },
        ))
    }

    /// Verify every chunk into temporary files, and only then move them into place.
    fn restore_parts(
        &self,
        l: &OrgLayout,
        sl: &SnapshotLayout,
        store: &ChunkStore,
        m: &Manifest,
    ) -> Result<(), SnapshotError> {
        let restore_dir = sl.restore_mem.parent().expect("restore dir");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(restore_dir)?;
        let mem_tmp = restore_dir.join("vm.mem.partial");
        let vol_tmp = l.volume_dir.join("data.img.partial");
        let result = (|| {
            for (name, tmp) in [(MEM_PART, &mem_tmp), (DISK_PART, &vol_tmp)] {
                let mut f = OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(tmp)?;
                store.restore(m.part(name)?, &mut f)?;
                f.sync_all()?;
            }
            Ok::<(), SnapshotError>(())
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(&mem_tmp);
            let _ = fs::remove_file(&vol_tmp);
            return Err(e);
        }
        fs::rename(&vol_tmp, &l.volume).map_err(|e| SnapshotError::io("restore the volume", e))?;
        fs::rename(&mem_tmp, &sl.restore_mem)
            .map_err(|e| SnapshotError::io("restore the memory", e))?;
        Ok(())
    }
}
