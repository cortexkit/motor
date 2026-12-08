use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::SigningKey;
use motor_lease::*;
use serde_json::Value;

fn vector() -> Value {
    serde_json::from_str(include_str!(
        "../../contracts/cloud/default-memory-lease.json"
    ))
    .unwrap()
}

fn seed(text: &str) -> SigningKey {
    let bytes: Vec<_> = text
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect();
    SigningKey::from_bytes(&bytes.try_into().unwrap())
}

fn decode(token: &str) -> Claims {
    serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap()
}

#[test]
fn default_memory_vectors_verify_and_enforce_mem_plus_burst() {
    let vector = vector();
    let key = seed(vector["test_only_job_seed_hex"].as_str().unwrap());
    let kid = vector["key_id"].as_str().unwrap();
    let mut keys = KeySet::default();
    keys.refresh(Ok(Jwks {
        keys: vec![JwksKey::from_key(kid, &key.verifying_key())],
    }))
    .unwrap();
    let now = vector["clock_ms"].as_u64().unwrap() / 1000;
    let cases = vector["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 4);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let request: LeaseRequest =
            serde_json::from_value(case["request"]["body"].clone()).unwrap();
        let reply: LeaseResponse = serde_json::from_value(case["reply"]["body"].clone()).unwrap();
        assert_eq!(request.job_id, reply.job_id);
        let claims = decode(&reply.job_token);
        assert_eq!(claims.jti, reply.job_id);
        // The reply carries the broker's genuine signature over these claims.
        assert_eq!(
            sign_token(&claims, kid, &key).unwrap(),
            reply.job_token,
            "{name}"
        );
        let burst = claims.mem_burst_mib.unwrap();
        let limit = claims.mem_mib.checked_add(burst).unwrap();
        println!(
            "case {name}: vcpus={} mem_mib={} mem_burst_mib={burst} limit={limit}",
            claims.vcpus, claims.mem_mib
        );
        // The recorded tokens carry no workspace hash, which current
        // registered-host verification requires. The refusal must name only
        // that missing binding, proving every earlier check passed: the
        // broker's signature, the stated memory and the burst allowance.
        assert_eq!(
            check_token(
                &reply.job_token,
                &keys,
                "host-a",
                Some(&reply.job_id),
                Purpose::Run,
                now
            )
            .unwrap_err()
            .check,
            "workspace_key_hash_missing",
            "{name}"
        );
        assert!(
            bind_requester(&claims, &request.requester_jwk).is_ok(),
            "{name}"
        );
        assert_eq!(memory_limit_mib(&claims), Some(limit), "{name}");
    }
}

#[test]
fn hand_signed_overbound_token_is_refused_and_has_no_limit() {
    let vector = vector();
    let key = seed(vector["test_only_job_seed_hex"].as_str().unwrap());
    let kid = vector["key_id"].as_str().unwrap();
    let mut keys = KeySet::default();
    keys.refresh(Ok(Jwks {
        keys: vec![JwksKey::from_key(kid, &key.verifying_key())],
    }))
    .unwrap();
    let now = vector["clock_ms"].as_u64().unwrap() / 1000;
    let token = vector["host_must_refuse"]["job_token"].as_str().unwrap();
    let claims = decode(token);
    // The hand-signed token reuses the first case's job and allocation with
    // one MiB too much allowance for the host bound.
    assert_eq!(claims.mem_mib, 12288);
    assert_eq!(claims.mem_burst_mib, Some(12289));
    println!(
        "host_must_refuse: vcpus={} mem_mib={} mem_burst_mib=12289 limit=None",
        claims.vcpus, claims.mem_mib
    );
    assert_eq!(
        check_token(token, &keys, "host-a", None, Purpose::Run, now)
            .unwrap_err()
            .check,
        "mem_burst_mib"
    );
    assert_eq!(memory_limit_mib(&claims), None);
}
