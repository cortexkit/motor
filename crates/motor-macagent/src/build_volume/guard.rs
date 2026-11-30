fn matches_build_disk(candidate: &str, whole_disk: &str, volume: &str) -> bool {
    candidate == whole_disk || candidate == volume
}

#[cfg(target_os = "macos")]
pub(super) use native::Guard;

#[cfg(target_os = "macos")]
mod native {
    use super::matches_build_disk;
    use dispatch2::{DispatchQueue, DispatchRetained};
    use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
    use objc2_disk_arbitration::{
        DADisk, DADissenter, DARegisterDiskEjectApprovalCallback,
        DARegisterDiskUnmountApprovalCallback, DASession, DAUnregisterApprovalCallback,
        kDADiskDescriptionMediaBSDNameKey, kDAReturnBusy,
    };
    use std::{
        ffi::c_void,
        panic::{AssertUnwindSafe, catch_unwind},
        ptr::NonNull,
        sync::mpsc,
        time::Instant,
    };

    pub(in crate::build_volume) struct Guard {
        queue: DispatchRetained<DispatchQueue>,
        registration: Option<Registration>,
        refusals: mpsc::Receiver<Refusal>,
    }

    struct Registration {
        session: CFRetained<DASession>,
        context: NonNull<Context>,
    }

    // SAFETY: The session and context are used only on the private serial
    // queue. Moving the owner between threads doesn't change that queue or
    // move the context out of its box. Dispatch sources can target any serial
    // queue; they are not tied to a particular thread.
    unsafe impl Send for Registration {}

    struct Context {
        whole_disk: String,
        volume: String,
        mounted: Instant,
        dissenter: CFRetained<DADissenter>,
        refusals: mpsc::Sender<Refusal>,
    }

    struct Refusal {
        request: &'static str,
        elapsed_ms: u128,
    }

    impl Guard {
        pub(in crate::build_volume) fn start(
            whole_disk: &str,
            volume: &str,
            mounted: Instant,
        ) -> Result<Self, &'static str> {
            let queue = DispatchQueue::new("motor.build-volume.guard", None);
            let (send, refusals) = mpsc::channel();
            let mut registration = Err("Disk Arbitration session did not start");
            queue.exec_sync(|| {
                registration = Registration::start(&queue, whole_disk, volume, mounted, send);
            });
            Ok(Self {
                queue,
                registration: Some(registration?),
                refusals,
            })
        }

        pub(in crate::build_volume) fn finish(mut self) -> Vec<String> {
            self.stop();
            self.refusals
                .try_iter()
                .map(|event| {
                    format!(
                        "motor: build-volume diagnostic guard: refused a disk-service {} request at {} ms since mount\n",
                        event.request, event.elapsed_ms,
                    )
                })
                .collect()
        }

        fn stop(&mut self) {
            if let Some(registration) = self.registration.take() {
                // Stop on the callback queue so no callback is using the
                // context when we unregister and free it.
                self.queue.exec_sync(move || registration.stop());
            }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            self.stop();
        }
    }

    impl Registration {
        fn start(
            queue: &DispatchQueue,
            whole_disk: &str,
            volume: &str,
            mounted: Instant,
            refusals: mpsc::Sender<Refusal>,
        ) -> Result<Self, &'static str> {
            // SAFETY: Use the default allocator and a valid reason string.
            let dissenter = catch_unwind(|| unsafe {
                let reason =
                    CFString::from_str("motor: the build volume is in use by a running job");
                DADissenter::new(None, kDAReturnBusy, Some(&reason))
            })
            .map_err(|_| "could not create a Disk Arbitration dissenter")?;
            // SAFETY: The default allocator is valid on the dispatch queue.
            let session = unsafe { DASession::new(None) }
                .ok_or("could not create a Disk Arbitration session")?;
            let context = NonNull::from(Box::leak(Box::new(Context {
                whole_disk: whole_disk.into(),
                volume: volume.into(),
                mounted,
                dissenter,
                refusals,
            })));
            let pointer = context.as_ptr().cast();
            // SAFETY: Both callbacks use this stable box while registered.
            // They run on this serial queue and are removed there before we
            // drop the box. None matches all disks; the callbacks check names.
            unsafe {
                DARegisterDiskUnmountApprovalCallback(&session, None, Some(unmount), pointer);
                DARegisterDiskEjectApprovalCallback(&session, None, Some(eject), pointer);
                session.set_dispatch_queue(Some(queue));
            }
            Ok(Self { session, context })
        }

        fn stop(self) {
            let pointer = self.context.as_ptr().cast();
            // SAFETY: These are the same callbacks and context registered on
            // this session. Unscheduling prevents any more deliveries.
            unsafe {
                for callback in [unmount as *mut c_void, eject as *mut c_void] {
                    if let Some(callback) = NonNull::new(callback) {
                        DAUnregisterApprovalCallback(&self.session, callback, pointer);
                    }
                }
                self.session.set_dispatch_queue(None);
            }
            drop(self.session);
            // SAFETY: This is the Box leaked at registration. No callback can
            // still read it because teardown ran on the same serial queue.
            drop(unsafe { Box::from_raw(self.context.as_ptr()) });
        }
    }

    // Disk Arbitration transfers ownership of a returned dissenter to its
    // caller. Use a new retain for each request and let it release that retain.
    fn approve(
        disk: NonNull<DADisk>,
        context: *mut c_void,
        request: &'static str,
    ) -> *const DADissenter {
        // The event's disk and the callback context are read-only; discarding
        // a failed callback leaves them valid for the next delivery.
        catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: Disk Arbitration supplies a live disk and the context
            // box registered with the callback. Both live through this call.
            let (disk, context) = unsafe { (disk.as_ref(), &*context.cast::<Context>()) };
            // In a callback this uses the event's description, not an RPC.
            let description = unsafe { disk.description() }?;
            // SAFETY: Disk descriptions have CFString keys and CFType values.
            let description = unsafe {
                CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(description)
            };
            let name = description
                .get(unsafe { kDADiskDescriptionMediaBSDNameKey })?
                .downcast::<CFString>()
                .ok()?;
            if !matches_build_disk(&name.to_string(), &context.whole_disk, &context.volume) {
                return None;
            }
            let _ = context.refusals.send(Refusal {
                request,
                elapsed_ms: context.mounted.elapsed().as_millis(),
            });
            Some(
                CFRetained::into_raw(context.dissenter.clone())
                    .as_ptr()
                    .cast_const(),
            )
        }))
        .ok()
        .flatten()
        .unwrap_or(std::ptr::null())
    }

    unsafe extern "C-unwind" fn unmount(
        disk: NonNull<DADisk>,
        context: *mut c_void,
    ) -> *const DADissenter {
        approve(disk, context, "unmount")
    }

    unsafe extern "C-unwind" fn eject(
        disk: NonNull<DADisk>,
        context: *mut c_void,
    ) -> *const DADissenter {
        approve(disk, context, "eject")
    }
}

#[cfg(test)]
mod tests {
    use super::matches_build_disk;

    #[test]
    fn guard_matches_the_whole_disk_and_its_synthesized_volume_only() {
        for name in ["disk4", "disk5s1"] {
            assert!(matches_build_disk(name, "disk4", "disk5s1"), "{name}");
        }
        for name in ["disk0", "disk40", "disk4s2", "disk5", "disk5s10", ""] {
            assert!(!matches_build_disk(name, "disk4", "disk5s1"), "{name}");
        }
    }
}
