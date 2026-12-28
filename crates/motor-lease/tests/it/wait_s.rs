use super::common::*;
use motor_lease::fake::{BrokerReply, BrokerRequest, FakeBroker};
use motor_lease::{ClientInfo, LeaseRequest};
use serde_json::{json, Value};

fn post_raw(broker: &mut FakeBroker, path: &str, body: &str) -> BrokerReply {
    broker.handle(
        BrokerRequest {
            content_type: Some("application/json"),
            method: "POST",
            path,
            bearer: Some(BEARER),
            host_headers: None,
            body: body.as_bytes(),
        },
        NOW,
    )
}

fn append_members(body: &str, members: &str) -> String {
    format!("{},{members}}}", body.strip_suffix('}').unwrap())
}

#[test]
fn fake_matches_all_pinned_wait_s_statuses_and_error_bodies() {
    #[derive(serde::Deserialize)]
    struct Example {
        wait_s_json: String,
        status: u16,
        reply: String,
    }

    let examples: Vec<Example> =
        serde_json::from_str(include_str!("../../contracts/cloud/wait-s-lease.json")).unwrap();
    assert_eq!(examples.len(), 8);
    let mut lease = lease_request();
    lease.avoid_host = Some(HOST.into());
    let body = serde_json::to_string(&lease).unwrap();
    for example in examples {
        // Keep the numeric spelling from the contract example, including the exponent.
        let members = format!(r#""wait_s":{}"#, example.wait_s_json);
        let raw = append_members(&body, &members);
        let response = post_raw(&mut broker(), "/v1/leases", &raw);
        let expected: Value = serde_json::from_str(&example.reply).unwrap();
        assert_eq!(
            (response.status, response.body),
            (example.status, expected),
            "wait_s: {}",
            example.wait_s_json
        );
    }
}

#[test]
fn absent_wait_s_preserves_legacy_bytes_and_present_wait_s_follows_client() {
    let mut lease = lease_request();
    let legacy = serde_json::to_string(&lease).unwrap();
    assert!(!legacy.contains("wait_s"));
    assert!(legacy.contains(r#""allow_spill":true,"requester_jwk":"#));
    assert_eq!(
        serde_json::from_str::<LeaseRequest>(&legacy).unwrap(),
        lease
    );

    lease.client = ClientInfo::new("1".into(), vec![]);
    let client = serde_json::to_string(&lease).unwrap();
    assert!(!client.contains("wait_s"));
    assert!(client.ends_with(r#""client":{"version":"1","can":[]}}"#));
    for wait_s in [0, 80] {
        lease.wait_s = Some(wait_s);
        let wire = serde_json::to_string(&lease).unwrap();
        assert_eq!(
            wire,
            append_members(&client, &format!(r#""wait_s":{wait_s}"#))
        );
        assert_eq!(serde_json::from_str::<LeaseRequest>(&wire).unwrap(), lease);
    }

    lease.client = None;
    let wire = serde_json::to_string(&lease).unwrap();
    assert!(wire.contains(r#""timeout_s":10,"requester_jwk":"#));
    assert!(wire.ends_with(r#""allow_spill":true,"wait_s":80}"#));
    lease.wait_s = None;
    assert_eq!(serde_json::to_string(&lease).unwrap(), legacy);
}

#[test]
fn changing_or_omitting_wait_s_keeps_the_same_booking() {
    let mut broker = broker();
    let mut lease = lease_request();
    lease.queue_key = Some("wait-key".into());
    lease.wait_s = Some(80);
    let booked = post(&mut broker, "/v1/leases", &lease, NOW);
    assert_eq!(booked.status, 201);
    // A replay must use the existing booking, not attempt a new admission.
    broker.knobs.refusal = Some((503, "no_capacity".into()));
    for wait_s in [Some(1), Some(0), None] {
        lease.wait_s = wait_s;
        assert_eq!(post(&mut broker, "/v1/leases", &lease, NOW), booked);
    }
}

#[test]
fn wait_s_rejects_null_malformed_values_and_out_of_range_serialization() {
    let mut lease = lease_request();
    let body = serde_json::to_string(&lease).unwrap();
    for (value, field) in [
        ("null", "wait_s"),
        ("true", "wait_s"),
        ("[]", "wait_s"),
        ("{}", "wait_s"),
        (r#""80""#, "wait_s"),
        ("-1", "wait_s"),
        ("81", "wait_s"),
        ("256", "wait_s"),
        ("1.0", "body"),
        ("8e1", "body"),
        ("-9007199254740992", "body"),
    ] {
        let raw = append_members(&body, &format!(r#""wait_s":{value}"#));
        assert!(serde_json::from_str::<LeaseRequest>(&raw).is_err(), "{raw}");
        let response = post_raw(&mut broker(), "/v1/leases", &raw);
        assert_eq!(
            (response.status, response.body),
            (400, json!({"error":"bad_request", "field":field})),
            "{raw}"
        );
    }
    for wait_s in [81, u8::MAX] {
        lease.wait_s = Some(wait_s);
        assert!(serde_json::to_string(&lease).is_err());
        assert!(serde_json::to_value(&lease).is_err());
    }
}

#[test]
fn wait_s_does_not_relax_strict_lease_decoding_or_apply_to_other_routes() {
    let lease = lease_request();
    let body = serde_json::to_string(&lease).unwrap();
    let mut broker = broker();
    for members in [
        r#""wait_s":80,"wait_s":0"#,
        r#""wait_s":80,"\u0077ait_s":0"#,
        r#""wait_s":80,"vcpus":2"#,
        r#""wait_s":80,"unknown":0"#,
        r#""wait_s":01"#,
        r#""wait_s":"#,
    ] {
        let raw = append_members(&body, members);
        assert!(serde_json::from_str::<LeaseRequest>(&raw).is_err(), "{raw}");
        assert_eq!(
            post_raw(&mut broker, "/v1/leases", &raw),
            BrokerReply::error(400, "bad_request"),
            "{raw}"
        );
    }

    issued(&mut broker, &lease, NOW);
    let release = format!("/v1/leases/{}/release", lease.job_id);
    let reattach = format!("/v1/leases/{}/reattach", lease.job_id);
    let attach_body = json!({"requester_jwk": lease.requester_jwk, "wait_s": 80});
    assert_eq!(
        post_raw(&mut broker, &release, r#"{"wait_s":80}"#),
        BrokerReply::error(400, "bad_request")
    );
    assert_eq!(
        post(&mut broker, &reattach, &attach_body, NOW),
        BrokerReply::error(400, "bad_request")
    );
}
