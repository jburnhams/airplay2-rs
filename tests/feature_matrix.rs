//! Sender against receiver (and real hardware), driven by
//! `feature_matrix/features.yaml`.
#![cfg(feature = "decoders")]

mod feature_matrix {
    pub mod ap2;
    pub mod audio;
    pub mod line_in;
    pub mod proxy;
    pub mod raop;
    pub mod spec;
}

use feature_matrix::spec::{self, Kind};

#[test]
fn every_device_lists_every_feature() {
    let spec = spec::load();
    for (name, device) in &spec.devices {
        let listed: Vec<_> = device.cases.keys().collect();
        let all: Vec<_> = spec.features.keys().collect();
        assert_eq!(listed, all, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn airplay1_generic() {
    spec::run("airplay1_generic").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn airplay1_gen1() {
    spec::run("airplay1_gen1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn airplay2_express_gen2() {
    spec::run("airplay2_express_gen2").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn airplay2_universal() {
    spec::run("airplay2_universal").await;
}

/// Real hardware runs one case at a time, and only when asked.
#[tokio::test(flavor = "multi_thread")]
async fn hardware() {
    for (name, device) in &spec::load().devices {
        if let Kind::Live = device.kind {
            spec::run(name).await;
        }
    }
}
