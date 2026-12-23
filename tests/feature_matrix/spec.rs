//! Reading the YAML and judging each case against what it says should happen.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use super::{ap2, raop};

pub type Outcome = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize)]
pub struct Spec {
    pub features: BTreeMap<String, String>,
    pub devices: BTreeMap<String, Device>,
}

#[derive(Deserialize)]
pub struct Device {
    pub kind: Kind,
    #[serde(default)]
    pub profile: String,
    pub address_env: Option<String>,
    pub cases: BTreeMap<String, Expect>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Raop,
    Ap2,
    Live,
}

#[derive(Deserialize, Clone)]
#[serde(untagged)]
pub enum Expect {
    Word(Word),
    Why(BTreeMap<String, String>),
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Word {
    Pass,
}

pub fn load() -> Spec {
    serde_yaml_ng::from_str(include_str!("features.yaml")).expect("features.yaml")
}

/// Run every case of one device and fail if any differs from the file.
pub async fn run(name: &str) {
    // RUST_LOG shows both ends; MATRIX_CASE picks one case to look at.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    let spec = load();
    let device = &spec.devices[name];
    let address = device
        .address_env
        .as_ref()
        .and_then(|variable| std::env::var(variable).ok());
    if matches!(device.kind, Kind::Live) && address.is_none() {
        println!("{name}: skipped, no address given");
        return;
    }
    let mdns = std::env::var("AIRPLAY_MATRIX_MDNS").is_ok_and(|value| value == "1");

    let only = std::env::var("MATRIX_CASE").ok();
    if let Some(wanted) = &only {
        assert!(
            device.cases.contains_key(wanted),
            "MATRIX_CASE: {name} has no case {wanted}"
        );
    }
    let mut wrong = Vec::new();
    for (case, expect) in &device.cases {
        let (must_pass, why) = match expect {
            Expect::Word(Word::Pass) => (true, ""),
            Expect::Why(map) => {
                let (word, why) = map.iter().next().expect("a status");
                match word.as_str() {
                    "known_failure" => (false, why.as_str()),
                    "unsupported" | "not_tested" => {
                        println!("{name} {case}: {word} ({why})");
                        continue;
                    }
                    other => panic!("{name} {case}: unknown status {other}"),
                }
            }
        };
        if only.as_ref().is_some_and(|wanted| wanted != case) {
            continue;
        }
        if case == "discovery" && !mdns {
            println!("{name} {case}: skipped, set AIRPLAY_MATRIX_MDNS=1");
            continue;
        }

        let (kind, profile, case_name, live) = (
            device.kind,
            device.profile.clone(),
            case.clone(),
            address.clone(),
        );
        // Its own task, so a panic is a failure of this case only.
        let mut task = tokio::spawn(async move {
            match kind {
                Kind::Raop => raop::case(&case_name, &profile, None).await,
                Kind::Live => raop::case(&case_name, &profile, live).await,
                Kind::Ap2 => ap2::case(&case_name, &profile).await,
            }
        });
        let result = match tokio::time::timeout(Duration::from_secs(30), &mut task).await {
            Ok(Ok(outcome)) => outcome.map_err(|error| error.to_string()),
            Ok(Err(panic)) => Err(panic.to_string()),
            Err(_) => {
                task.abort();
                Err("timed out after 30 s".to_string())
            }
        };
        match (must_pass, result) {
            (true, Ok(())) => println!("{name} {case}: pass"),
            (false, Err(error)) => println!("{name} {case}: known failure ({why}): {error}"),
            (true, Err(error)) => wrong.push(format!("{case}: {error}")),
            (false, Ok(())) => wrong.push(format!(
                "{case}: passes now, so update features.yaml ({why})"
            )),
        }
    }
    assert!(wrong.is_empty(), "{name}:\n  {}", wrong.join("\n  "));
}
