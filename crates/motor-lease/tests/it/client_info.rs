//! The optional member that says which client asks.
use super::common::*;
use motor_lease::*;
use serde_json::json;

#[test]
fn a_client_has_a_short_version_and_a_few_plain_words() {
    let client = |version: &str, can: &[&str]| {
        ClientInfo::new(
            version.into(),
            can.iter().map(ToString::to_string).collect(),
        )
    };
    let valid = client("0.1.0+01234567", &["queue_place", "x2"]).unwrap();
    assert_eq!(valid.version(), "0.1.0+01234567");
    assert_eq!(valid.can(), ["queue_place", "x2"]);
    let words: Vec<_> = (0..33).map(|i| format!("word{i}")).collect();
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    assert!(client(&"v".repeat(64), &words[..32]).is_some());
    assert!(client("1", &[&"a".repeat(48)]).is_some());
    for (version, can) in [
        ("", vec![]),
        (&*"v".repeat(65), vec![]),
        ("1\n", vec![]),
        ("1ä", vec![]),
        ("1", vec![""]),
        ("1", vec!["Upper"]),
        ("1", vec!["with-dash"]),
        ("1", vec![&*"a".repeat(49)]),
        ("1", words),
        ("1", vec!["one", "two", "one"]),
    ] {
        assert!(client(version, &can).is_none(), "{version:?} {can:?}");
        let body = json!({"version": version, "can": can});
        assert!(serde_json::from_value::<ClientInfo>(body).is_err());
    }
}

#[test]
fn requests_carry_the_client_last_and_only_if_there_is_one() {
    let mut lease = lease_request();
    let legacy = serde_json::to_string(&lease).unwrap();
    assert!(!legacy.contains("client"));
    assert!(legacy.contains(r#""allow_spill":true,"requester_jwk":"#));
    lease.queue_key = Some("build-1".into());
    let before = serde_json::to_string(&lease).unwrap();
    assert!(!before.contains("client"));
    lease.client = ClientInfo::new("0.1.0".into(), Vec::new());
    let named = serde_json::to_string(&lease).unwrap();
    let member = r#","client":{"version":"0.1.0","can":[]}}"#;
    assert_eq!(
        named,
        format!("{}{member}", before.strip_suffix('}').unwrap())
    );
    assert_eq!(serde_json::from_str::<LeaseRequest>(&named).unwrap(), lease);

    let mut attach = ReattachRequest {
        requester_jwk: lease.requester_jwk.clone(),
        client: None,
    };
    let before = serde_json::to_string(&attach).unwrap();
    assert!(!before.contains("client"));
    attach.client = lease.client;
    let named = serde_json::to_string(&attach).unwrap();
    assert_eq!(
        named,
        format!("{}{member}", before.strip_suffix('}').unwrap())
    );
    assert_eq!(
        serde_json::from_str::<ReattachRequest>(&named).unwrap(),
        attach
    );

    for client in [
        json!(null),
        json!({"version": "1"}),
        json!({"version": "1", "can": [], "x": 1}),
    ] {
        let mut body = serde_json::to_value(lease_request()).unwrap();
        body["client"] = client;
        assert!(serde_json::from_value::<LeaseRequest>(body).is_err());
    }
}
