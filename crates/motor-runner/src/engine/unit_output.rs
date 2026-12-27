//! Follow the durable stdout and stderr logs of an isolated job.
use super::*;
use std::io::{Seek, SeekFrom};

pub(super) enum OutputPass<'a> {
    Data,
    End,
    Recover { eof: bool, remaining: &'a mut u64 },
}

impl OutputPass<'_> {
    pub(super) fn eof(&self) -> bool {
        matches!(self, Self::End | Self::Recover { eof: true, .. })
    }

    pub(super) fn recovering(&self) -> bool {
        matches!(self, Self::Recover { .. })
    }
}

const STREAMS: [(&str, OutputStream); 2] = [
    ("stdout", OutputStream::Stdout),
    ("stderr", OutputStream::Stderr),
];

impl Runner {
    pub(super) fn monitor_unit(&self, id: Uuid) {
        if let Err(error) = self.follow_unit(id) {
            tracing::error!(%id, %error, "durable job monitoring failed");
            // Keep the live unit's workspace reserved even if its output cannot
            // be saved. Only release it after the unit has actually stopped.
            let unit_exited = loop {
                let process = self.core.inner.lock().unwrap().jobs[&id].process;
                match self.unit_alive(process) {
                    Ok(Some(true)) | Err(_) => {
                        std::thread::park_timeout(Duration::from_millis(500))
                    }
                    Ok(alive) => break alive == Some(false),
                }
            };
            if disk::storage_full(&error) {
                let mut inner = self.core.inner.lock().unwrap();
                inner
                    .jobs
                    .get_mut(&id)
                    .unwrap()
                    .execution_evidence
                    .get_or_insert_with(Default::default)
                    .output_storage_full = true;
                drop(inner);
                self.release_disk_reserve();
            }
            let job = self.core.inner.lock().unwrap().jobs[&id].clone();
            // Replay failures do not invalidate independent exit evidence.
            let result = if job.durable_output {
                let directory = self
                    .core
                    .trees
                    .state
                    .join("sandboxes")
                    .join(id.to_string())
                    .join("output");
                self.finish_ended_unit(id, job.process, &directory, Some(&error), unit_exited)
            } else {
                self.finish_execution(
                    id,
                    Err(io::Error::other(format!("monitor_output: {error}"))),
                    unit_exited,
                )
            };
            if let Err(error) = result {
                tracing::error!(%id, %error, "terminal bookkeeping failed");
            }
        }
    }

    /// Once the command has stopped it may have freed enough scratch space
    /// to copy the rest of its logs. Only the owner of finalization tries,
    /// once per stream, before adding any runner messages or file records.
    pub(super) fn recover_unit_output(
        &self,
        id: Uuid,
        directory: &Path,
        evidence: &mut terminal_evidence::ExecutionEvidence,
    ) {
        self.reset_output_cursors(id, true);
        let mut remaining = REPLAY_BYTES;
        for (name, stream) in STREAMS {
            if let Err(error) =
                self.recover_stream(id, &directory.join(name), stream, &mut remaining)
            {
                tracing::warn!(job_id = %id, stream = name, %error, "could not recover job output");
                evidence.output_incomplete = true;
                if disk::storage_full(&error) {
                    evidence.output_storage_full = true;
                    self.release_disk_reserve();
                }
            }
        }
    }

    fn recover_stream(
        &self,
        id: Uuid,
        path: &Path,
        stream: OutputStream,
        remaining: &mut u64,
    ) -> io::Result<()> {
        let mut file = crate::filesystem::read_nofollow(path)?;
        let end = file.metadata()?.len();
        let mut offset = self.output_cursor(id, &stream);
        // A failed copy can leave an arbitrarily large backlog. Bound both
        // the input and the expanded output, without skipping any bytes.
        if end < offset {
            return Err(io::Error::other("output log shortened during collection"));
        }
        if end - offset > REPLAY_BYTES {
            return Err(io::Error::other("unread output exceeds replay limit"));
        }
        file.seek(SeekFrom::Start(offset))?;
        let log = self.job_log(id);
        while offset < end {
            let mut bytes = vec![0; (end - offset).min(OUTPUT_LOG_READ_BYTES) as usize];
            file.read_exact(&mut bytes)?;
            offset += bytes.len() as u64;
            let _write = log.write_for_output();
            self.output_pages_locked(
                id,
                stream.clone(),
                &bytes,
                Some(offset),
                OutputPass::Recover {
                    eof: offset == end,
                    remaining,
                },
                &log,
            )?;
        }
        Ok(())
    }

    pub(super) fn check_recovery_space(
        &self,
        id: Uuid,
        bytes: usize,
        remaining: &mut u64,
    ) -> io::Result<()> {
        let bytes = bytes as u64;
        *remaining = remaining
            .checked_sub(bytes)
            .ok_or_else(|| io::Error::other("recovered output exceeds replay limit"))?;
        // The atomic terminal save needs another copy of the job record
        // plus the terminal frame. Don't spend that space recovering output.
        let record = fs::metadata(self.record_path(id))?.len();
        let free = (self.core.config.free_space_probe)(&self.core.trees.state)?;
        if free < record.saturating_add(MAX_FRAME_BYTES as u64 + bytes) {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        Ok(())
    }

    pub(super) fn recovery_diagnostic(
        &self,
        id: Uuid,
        process: Option<platform::ProcessIdentity>,
        alive: bool,
    ) -> io::Result<()> {
        let unit = process
            .and_then(|p| p.unit)
            .map(|id| self.core.backend.unit_name(&self.core.config, id))
            .unwrap_or_else(|| "unrecorded".into());
        self.output(id, OutputStream::Stderr,
            format!("runner recovery: job_id={id} outcome_unknown unit={unit} unit_alive={alive}; runner will not retry the job automatically; query exec.status or exec.attach by job_id\n").as_bytes())
    }
    pub(super) fn follow_unit(&self, id: Uuid) -> io::Result<()> {
        self.start_working_memory(id);
        self.reset_output_cursors(id, false);
        let (process, durable) = {
            let inner = self.core.inner.lock().unwrap();
            let job = &inner.jobs[&id];
            (job.process, job.durable_output)
        };
        let directory = self
            .core
            .trees
            .state
            .join("sandboxes")
            .join(id.to_string())
            .join("output");
        if !durable {
            self.output(id, OutputStream::Stderr,
                format!("runner recovery: job_id={id} reattached unit={} unit_alive=true; legacy pipe output lost\n",
                    process.and_then(|p| p.unit).map(|u| self.core.backend.unit_name(&self.core.config, u)).unwrap_or_default()).as_bytes())?;
        }
        let mut alive = true;
        let mut unit_exited = false;
        let mut inspect_at = std::time::Instant::now();
        #[cfg(target_os = "linux")]
        let mut polling = crate::systemd::PollBackoff::monitoring();
        loop {
            // Poll systemctl less often than we tail output to keep quiet jobs cheap.
            if std::time::Instant::now() >= inspect_at {
                let job = self.core.inner.lock().unwrap().jobs[&id].clone();
                let evidence = self.execution_evidence(&job);
                self.core
                    .inner
                    .lock()
                    .unwrap()
                    .jobs
                    .get_mut(&id)
                    .unwrap()
                    .execution_evidence = Some(evidence);
                let was_alive = alive;
                alive = match self.unit_alive(process) {
                    Ok(alive) => {
                        unit_exited = alive == Some(false);
                        alive == Some(true)
                    }
                    Err(error) => {
                        tracing::warn!(%id, %error, "cannot inspect reattached unit; retrying");
                        std::thread::park_timeout(Duration::from_millis(500));
                        continue;
                    }
                };
                #[cfg(target_os = "linux")]
                let delay = polling.next_delay();
                #[cfg(not(target_os = "linux"))]
                let delay = Duration::from_millis(500);
                inspect_at = std::time::Instant::now() + delay;
                if was_alive && !alive {
                    let kill = self.core.inner.lock().unwrap().jobs[&id].kill.clone();
                    if let Some((killed, at)) = kill {
                        tracing::info!(job_id = %id, killed = ?killed,
                            since_kill_ms = self.now().saturating_sub(at), "killed job's unit exit observed");
                    }
                }
            }
            let mut unread_output = false;
            if durable {
                for (name, stream) in STREAMS {
                    let offset = self.output_cursor(id, &stream);
                    let read = || -> io::Result<Vec<u8>> {
                        let mut file = crate::filesystem::read_nofollow(&directory.join(name))?;
                        file.seek(SeekFrom::Start(offset))?;
                        let mut bytes = Vec::new();
                        file.take(OUTPUT_LOG_READ_BYTES).read_to_end(&mut bytes)?;
                        Ok(bytes)
                    };
                    match read() {
                        Ok(bytes) if !bytes.is_empty() => {
                            self.output_at(id, stream, &bytes, Some(offset + bytes.len() as u64))?;
                            // After exit, read through EOF on both streams. Even a
                            // short final read may leave a partial path to flush.
                            unread_output |= !alive || bytes.len() as u64 == OUTPUT_LOG_READ_BYTES;
                            continue;
                        }
                        Err(error) if alive => {
                            // A log read failure cannot release a live unit's
                            // workspace. Keep monitoring it until it really ends.
                            tracing::warn!(%id, %error, "reattached output unavailable");
                        }
                        Err(error) => return Err(error),
                        Ok(_) if !alive => {
                            self.end_output(id, stream, Some(offset))?;
                        }
                        _ => {}
                    }
                }
            }
            if !alive {
                if durable {
                    if unread_output {
                        let inner = self.core.inner.lock().unwrap();
                        if !inner.finalizing.contains(&id) && inner.jobs[&id].terminal.is_none() {
                            continue;
                        }
                    }
                    // Even when a cancellation is already finalizing, this
                    // monitor can still supply the unit's real exit status.
                    return self.finish_ended_unit(id, process, &directory, None, unit_exited);
                }
                return self.finish_execution(
                    id,
                    Err(io::Error::other(
                        "legacy_unit_ended: no retained exit status",
                    )),
                    unit_exited,
                );
            }
            // Pause only once the logs are read to their end. A waiting cancel
            // still goes ahead of the next output commit.
            if !unread_output {
                std::thread::park_timeout(Duration::from_millis(25));
            }
        }
    }
}
