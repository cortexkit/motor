use super::{build_request, main_checked, parse_args, Invocation, EXIT_USAGE};

#[test]
fn net_flag_sends_outbound_network_and_default_omits_it() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-net");
    crate::snapshot::git(scratch.path(), &["init", "--quiet"]).unwrap();
    for net in [false, true] {
        let mut words = vec!["--cwd".to_owned(), scratch.path().display().to_string()];
        if net {
            words.push("--net".into());
        }
        words.extend(["--".into(), "true".into()]);
        let Ok(Invocation::Run(args)) = parse_args(&words) else {
            panic!("expected a run")
        };
        assert_eq!(args.net, net);
        let request = build_request(&args).unwrap();
        let params = serde_json::to_value(&request).unwrap();
        if net {
            assert_eq!(request.network, Some(motor_protocol::Network::Outbound));
            assert_eq!(params["network"], "outbound");
        } else {
            assert_eq!(request.network, None);
            assert!(params.get("network").is_none(), "{params}");
        }
    }
}

#[test]
fn offline_flag_sends_offline_network() {
    let scratch = cortexkit_test_support::ScratchDir::new("cli-offline");
    crate::snapshot::git(scratch.path(), &["init", "--quiet"]).unwrap();
    let mut input = vec!["--cwd".to_owned(), scratch.path().display().to_string()];
    input.extend(["--boat-only", "--offline", "--", "true"].map(str::to_owned));
    let Ok(Invocation::Run(args)) = parse_args(&input) else {
        panic!("expected a Boat-only run")
    };
    assert!(args.boat_only);
    let request = build_request(&args).unwrap();
    assert_eq!(
        serde_json::to_value(&request).unwrap()["network"],
        "offline"
    );
}

#[tokio::test]
async fn net_and_offline_conflict_before_submission_in_either_order() {
    for flags in [["--net", "--offline"], ["--offline", "--net"]] {
        let input = [flags[0], flags[1], "--", "true"].map(str::to_owned);
        assert_eq!(
            parse_args(&input),
            Err("--net and --offline cannot be combined".into())
        );
        assert_eq!(
            main_checked(&input, &crate::wsl::Checks::default()).await,
            EXIT_USAGE
        );
    }
}
