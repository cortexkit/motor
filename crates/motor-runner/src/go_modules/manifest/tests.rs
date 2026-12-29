use super::*;
use std::{
    io,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

fn parse_text(text: &str, kind: Kind<'_>) -> Result<Manifest, InputError> {
    let control = Control::new(&|| Ok(()), Instant::now() + Duration::from_secs(30));
    parse(text.as_bytes(), kind, &control)
}

#[test]
fn dependency_ignores_non_graph_directives_and_entire_blocks() {
    let text = r#"module "example.com/dep"
future a b c d e f g
toolchain "\q"
replace (
    "\q \" \x29 //" // Neither the escape nor the parentheses delimit the block.
    `( ) //` // Raw strings can also contain delimiter text.
    require example.com/not-an-edge v1.0.0
)
future settings (
    require example.com/also-not-an-edge v1.0.0
) // A comment may follow the closing delimiter.
future ()
require (
    example.com/edge v1.2.3 // indirect
)
"#;
    let parsed = parse_text(text, Kind::RequirementsOnly).unwrap();
    assert_eq!(parsed.module.as_deref(), Some("example.com/dep"));
    assert_eq!(
        parsed.requires,
        [ModuleVersion {
            path: "example.com/edge".into(),
            version: "v1.2.3".into(),
        }]
    );
    assert!(parsed.replaces.is_empty());
}

#[test]
fn dependency_parses_lax_go_version_without_enabling_pruning() {
    let parsed = parse_text(
        "module example.com/dep\ngo v1.16.0\n",
        Kind::RequirementsOnly,
    )
    .unwrap();
    assert_eq!(
        parsed.go,
        Some(GoVersion {
            major: 1,
            minor: 16,
            patch: 0,
            prerelease: false,
        })
    );
    for (go, pruning) in [("1.17rc1", false), ("v1.17rc1", true), ("1.17.0", true)] {
        let text = format!("module example.com/dep\ngo {go}\n");
        let parsed = parse_text(&text, Kind::RequirementsOnly).unwrap();
        assert_eq!(parsed.go.unwrap().supports_pruning(), pruning, "{go}");
    }
    for go in [
        "v1.16",
        "v1.016.0",
        "\"1.16\"",
        "1.16 extra",
        "1.16\ngo 1.17",
    ] {
        let text = format!("module example.com/dep\ngo {go}\n");
        assert!(
            matches!(
                parse_text(&text, Kind::RequirementsOnly),
                Err(InputError::Syntax)
            ),
            "{go}"
        );
    }
}

#[test]
fn dependency_requires_a_valid_module_declaration() {
    for text in [
        "go 1.16\nrequire example.com/edge v1.2.3\n",
        "module \"\"\n",
        "module example.com/.invalid\n",
        "module example.com/dep\nmodule example.com/another\n",
    ] {
        assert!(
            matches!(
                parse_text(text, Kind::RequirementsOnly),
                Err(InputError::Syntax)
            ),
            "accepted {text:?}"
        );
    }
}

#[test]
fn dependency_rejects_unclosed_ignored_syntax() {
    for text in [
        "module example.com/dep\nfuture (\nrequire example.com/edge v1.2.3\n",
        "module example.com/dep\nfuture (\n\"unterminated\n)\n",
        "module example.com/dep\nfuture (\n) require example.com/edge v1.2.3\n",
        "module example.com/dep\nfuture (\nnested (\n)\nrequire example.com/edge v1.2.3\n)\n",
    ] {
        assert!(
            matches!(
                parse_text(text, Kind::RequirementsOnly),
                Err(InputError::Syntax)
            ),
            "accepted {text:?}"
        );
    }
}

#[test]
fn dependency_normalizes_require_versions_and_checks_path_major() {
    let text = r#"module (
    example.com/dep
)
require "example.com/edge" "v1.2"
require example.com/edge v1.3.0+build.meta
require example.com/another v2.0.0+incompatible
require example.com/another/v2 v2
require gopkg.in/check.v1 v0.0.0-20161208181325-20d25e280405
"#;
    let parsed = parse_text(text, Kind::RequirementsOnly).unwrap();
    assert_eq!(parsed.module.as_deref(), Some("example.com/dep"));
    assert_eq!(
        parsed
            .requires
            .iter()
            .map(|edge| (edge.path.as_str(), edge.version.as_str()))
            .collect::<Vec<_>>(),
        [
            ("example.com/edge", "v1.2.0"),
            ("example.com/edge", "v1.3.0"),
            ("example.com/another", "v2.0.0+incompatible"),
            ("example.com/another/v2", "v2.0.0"),
            ("gopkg.in/check.v1", "v0.0.0-20161208181325-20d25e280405"),
        ]
    );
    for reject in [
        "example.com/edge/v2 v1.0.0",
        "example.com/edge/v1 v1.0.0",
        "example.com/edge v2.0.0",
        "example.com/edge latest",
        "example.com/edge v1.2.3+bad..build",
        "example.com/edge v1.2.3 extra",
    ] {
        let text = format!("module example.com/dep\nrequire {reject}\n");
        assert!(
            matches!(
                parse_text(&text, Kind::RequirementsOnly),
                Err(InputError::Syntax)
            ),
            "{reject}"
        );
    }
}

#[test]
fn dependency_checks_cancellation_while_skipping_a_block() {
    let checks = AtomicUsize::new(0);
    let stop = || {
        if checks.fetch_add(1, Ordering::Relaxed) < 2 {
            Ok(())
        } else {
            Err(io::Error::from(io::ErrorKind::Interrupted))
        }
    };
    let control = Control::new(&stop, Instant::now() + Duration::from_secs(30));
    let text = format!(
        "module example.com/dep\nfuture (\n{}",
        "unused data\n".repeat(256)
    );
    assert!(matches!(
        parse(text.as_bytes(), Kind::RequirementsOnly, &control),
        Err(InputError::Stopped(err)) if err.kind() == io::ErrorKind::Interrupted
    ));
}

#[test]
fn main_and_workspace_remain_strict() {
    let dir = Path::new("");
    for (kind, prefix) in [
        (Kind::Main(dir), "module example.com/main\n"),
        (Kind::Workspace(dir), ""),
    ] {
        for directive in [
            "go v1.16.0\n",
            "future flag\n",
            "toolchain \"\\q\"\n",
            "require example.com/edge v1\n",
        ] {
            assert!(matches!(
                parse_text(&format!("{prefix}{directive}"), kind),
                Err(InputError::Syntax)
            ));
        }
    }
}
