//! Which paths a job's output names differently from its caller, and the shared
//! substitution that replaces them.

pub(crate) use motor_protocol::output_rewrite::{Rewrite, Stream};

#[cfg(target_os = "linux")]
pub(crate) fn for_job(config: &crate::Config, request: &motor_protocol::Run) -> Vec<Rewrite> {
    if config.vm_instance() {
        return Vec::new();
    }
    crate::caller_path::fixed_paths(config, request)
        .ok()
        .flatten()
        .map(|fixed| {
            std::iter::once(Rewrite {
                fixed: fixed.checkout.to_string_lossy().into_owned(),
                caller: crate::caller_path::caller_checkout(request)
                    .to_string_lossy()
                    .into_owned(),
            })
            .chain(
                fixed
                    .siblings
                    .iter()
                    .zip(&request.siblings)
                    .map(|(fixed, sibling)| Rewrite {
                        fixed: fixed.to_string_lossy().into_owned(),
                        caller: crate::caller_path::sibling(sibling).caller.text().clone(),
                    }),
            )
            .collect()
        })
        .unwrap_or_default()
}
