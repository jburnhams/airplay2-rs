use std::collections::HashMap;

use crate::control::volume::Volume;
use crate::group::manager::*;
use crate::types::{AirPlayDevice, DeviceCapabilities};

fn test_device(id: &str) -> AirPlayDevice {
    AirPlayDevice {
        id: id.to_string(),
        name: format!("Device {id}"),
        model: None,
        addresses: vec!["127.0.0.1".parse().unwrap()],
        port: 7000,
        capabilities: DeviceCapabilities::default(),
        raop_port: None,
        raop_capabilities: None,
        txt_records: HashMap::default(),
        last_seen: None,
        ipv6_scope_id: None,
    }
}

#[test]
fn test_group_add_remove() {
    let mut group = DeviceGroup::new("Test Group");

    group.add_member(test_device("device1"));
    group.add_member(test_device("device2"));

    assert_eq!(group.member_count(), 2);
    assert!(group.members()[0].is_leader);
    assert!(!group.members()[1].is_leader);

    // Remove leader
    group.remove_member("device1");
    assert_eq!(group.member_count(), 1);
    assert!(group.members()[0].is_leader);
}

#[test]
fn test_effective_volume() {
    let mut group = DeviceGroup::new("Test");
    group.add_member(test_device("d1"));

    group.set_volume(Volume::from_percent(50));
    group.set_member_volume("d1", Volume::from_percent(80));

    let effective = group.effective_volume("d1");
    // 50% * 80% = 40%
    assert_eq!(effective.as_percent(), 40);
}

#[tokio::test]
async fn test_group_manager() {
    let manager = GroupManager::new();

    let group_id = manager.create_group("Living Room").await;
    manager
        .add_device_to_group(&group_id, test_device("speaker1"))
        .await
        .unwrap();
    manager
        .add_device_to_group(&group_id, test_device("speaker2"))
        .await
        .unwrap();

    let group = manager.get_group(&group_id).await.unwrap();
    assert_eq!(group.member_count(), 2);
}

#[tokio::test]
async fn test_create_group_with_devices() {
    let manager = GroupManager::new();
    let devices = vec![test_device("d1"), test_device("d2")];

    let group_id = manager
        .create_group_with_devices("Group 1", devices)
        .await
        .unwrap();

    let group = manager.get_group(&group_id).await.unwrap();
    assert_eq!(group.member_count(), 2);
}

#[tokio::test]
async fn test_create_group_with_devices_fail_already_grouped() {
    let manager = GroupManager::new();
    let d1 = test_device("d1");

    // First group
    let _g1 = manager
        .create_group_with_devices("Group 1", vec![d1.clone()])
        .await
        .unwrap();

    // Second group with same device
    let result = manager.create_group_with_devices("Group 2", vec![d1]).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_add_device_fail_already_grouped() {
    let manager = GroupManager::new();
    let d1 = test_device("d1");

    let g1 = manager.create_group("Group 1").await;
    manager.add_device_to_group(&g1, d1.clone()).await.unwrap();

    let g2 = manager.create_group("Group 2").await;
    let result = manager.add_device_to_group(&g2, d1).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_delete_group() {
    let manager = GroupManager::new();
    let d1 = test_device("d1");
    let d2 = test_device("d2");

    let group_id = manager
        .create_group_with_devices("Test Delete", vec![d1.clone(), d2.clone()])
        .await
        .unwrap();

    // Verify devices are in the group
    assert_eq!(
        manager.find_device_group("d1").await,
        Some(group_id.clone())
    );
    assert_eq!(
        manager.find_device_group("d2").await,
        Some(group_id.clone())
    );

    // Delete group
    let deleted_group = manager.delete_group(&group_id).await;
    assert!(deleted_group.is_some());
    assert_eq!(deleted_group.unwrap().name, "Test Delete");

    // Verify group is gone
    assert!(manager.get_group(&group_id).await.is_none());

    // Verify devices are no longer mapped to the group
    assert!(manager.find_device_group("d1").await.is_none());
    assert!(manager.find_device_group("d2").await.is_none());
}

#[tokio::test]
async fn test_remove_device_from_group() {
    let manager = GroupManager::new();
    let d1 = test_device("d1");
    let d2 = test_device("d2");

    let group_id = manager
        .create_group_with_devices("Test Remove", vec![d1.clone(), d2.clone()])
        .await
        .unwrap();

    // Remove d1
    let result = manager.remove_device_from_group("d1").await;
    assert!(result.is_ok());

    // Verify d1 is no longer in group mapping
    assert!(manager.find_device_group("d1").await.is_none());

    // Verify group member count is 1
    let group = manager.get_group(&group_id).await.unwrap();
    assert_eq!(group.member_count(), 1);
    assert!(group.member("d1").is_none());
    assert!(group.member("d2").is_some());

    // Verify d2 was promoted to leader if it wasn't already
    assert!(group.leader().is_some());
    assert_eq!(group.leader().unwrap().device.id, "d2");

    // Remove d2 (last member)
    let result = manager.remove_device_from_group("d2").await;
    assert!(result.is_ok());

    // Verify group is automatically deleted when empty
    assert!(manager.get_group(&group_id).await.is_none());
}

#[tokio::test]
async fn test_all_groups() {
    let manager = GroupManager::new();
    let d1 = test_device("d1");
    let d2 = test_device("d2");

    let _g1 = manager
        .create_group_with_devices("G1", vec![d1])
        .await
        .unwrap();
    let _g2 = manager
        .create_group_with_devices("G2", vec![d2])
        .await
        .unwrap();

    let groups = manager.all_groups().await;
    assert_eq!(groups.len(), 2);
    let names: Vec<String> = groups.into_iter().map(|g| g.name).collect();
    assert!(names.contains(&"G1".to_string()));
    assert!(names.contains(&"G2".to_string()));
}

#[tokio::test]
async fn test_set_volumes() {
    let manager = GroupManager::new();
    let d1 = test_device("d1");
    let d2 = test_device("d2");

    let group_id = manager
        .create_group_with_devices("Volume Test", vec![d1.clone(), d2.clone()])
        .await
        .unwrap();

    // Set group volume
    let result = manager
        .set_group_volume(&group_id, Volume::from_percent(50))
        .await;
    assert!(result.is_ok());

    // Set member volume
    let result = manager
        .set_member_volume(&group_id, "d1", Volume::from_percent(80))
        .await;
    assert!(result.is_ok());

    // Verify group volume
    let group = manager.get_group(&group_id).await.unwrap();
    assert_eq!(group.volume().as_percent(), 50);

    // Verify effective volumes
    // d1: 50% * 80% = 40%
    assert_eq!(group.effective_volume("d1").as_percent(), 40);
    // d2: 50% * 100% (default max) = 50%
    assert_eq!(group.effective_volume("d2").as_percent(), 50);
}

#[tokio::test]
async fn test_invalid_device_not_found() {
    let manager = GroupManager::new();
    let group_id = GroupId::from_string("nonexistent");

    let result = manager.set_group_volume(&group_id, Volume::MAX).await;
    assert!(result.is_err());

    let result = manager
        .set_member_volume(&group_id, "d1", Volume::MAX)
        .await;
    assert!(result.is_err());
}

#[test]
fn test_device_group_with_leader() {
    let leader = test_device("leader");
    let group = DeviceGroup::with_leader("Leader Group", leader);

    assert_eq!(group.name, "Leader Group");
    assert_eq!(group.member_count(), 1);

    let member = group.member("leader").unwrap();
    assert!(member.is_leader);
    assert_eq!(member.volume, Volume::MAX); // Default individual volume

    // Group volume should be default
    assert_eq!(group.volume(), Volume::DEFAULT);
}

#[tokio::test]
async fn test_group_manager_default() {
    let manager = GroupManager::default();

    let groups = manager.all_groups().await;
    assert!(groups.is_empty());
}

#[test]
fn test_effective_volume_rounding() {
    let mut group = DeviceGroup::new("Round Test");
    group.add_member(test_device("d1"));

    // Set group to 50%, member to 15%
    group.set_volume(Volume::from_percent(50));
    group.set_member_volume("d1", Volume::from_percent(15));

    // 0.5 * 0.15 = 0.075 -> 7.5%, which should round to 8%
    let effective = group.effective_volume("d1");
    assert_eq!(effective.as_percent(), 8);
}

#[tokio::test]
async fn test_remove_device_from_group_not_found() {
    let manager = GroupManager::new();

    // Removing a device that is not in any group should return Ok(()) gracefully
    let result = manager.remove_device_from_group("nonexistent_device").await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_set_volume_non_existent_device() {
    let manager = GroupManager::new();
    let group_id = manager.create_group("Empty Group").await;

    // Setting volume for a device that is not in the group should return Ok(())
    // since the logic just iterates and finds nothing or sets member.volume
    let result = manager
        .set_member_volume(&group_id, "nonexistent", Volume::MAX)
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_add_device_group_not_found() {
    let manager = GroupManager::new();
    let result = manager
        .add_device_to_group(&GroupId::from_string("nonexistent"), test_device("d1"))
        .await;

    assert!(result.is_err());
    match result {
        Err(crate::error::AirPlayError::GroupNotFound { group_id }) => {
            assert_eq!(group_id, "nonexistent");
        }
        _ => panic!("Expected GroupNotFound error"),
    }
}

#[tokio::test]
async fn test_create_group_with_multiple_devices_success() {
    let manager = GroupManager::new();
    let devices = vec![test_device("d1"), test_device("d2"), test_device("d3")];

    let group_id = manager
        .create_group_with_devices("Group 3", devices)
        .await
        .unwrap();

    let group = manager.get_group(&group_id).await.unwrap();
    assert_eq!(group.member_count(), 3);
    assert!(group.member("d1").unwrap().is_leader);
    assert!(!group.member("d2").unwrap().is_leader);
    assert!(!group.member("d3").unwrap().is_leader);
}

#[tokio::test]
async fn test_multiroom_player_initial_state_and_validation() {
    let mut player = super::MultiRoomPlayer::new(crate::AirPlayConfig::default());
    assert_eq!(player.member_count(), 0);
    assert_eq!(player.devices().len(), 0);
    // Formatted 8-4-4-4-12 UUID string
    assert_eq!(player.group_uuid().len(), 36);
    assert_eq!(player.group_uuid().matches('-').count(), 4);

    // Empty device list is rejected
    let err = player.connect_all(&[]).await.unwrap_err();
    assert!(matches!(
        err,
        crate::error::AirPlayError::InvalidParameter { .. }
    ));

    // Pause / play when idle return InvalidState
    assert!(matches!(
        player.pause().await,
        Err(crate::error::AirPlayError::InvalidState { .. })
    ));
    assert!(matches!(
        player.play().await,
        Err(crate::error::AirPlayError::InvalidState { .. })
    ));

    // Setting volume on unknown member returns DeviceNotFound
    assert!(matches!(
        player.set_member_volume("missing", 0.5).await,
        Err(crate::error::AirPlayError::DeviceNotFound { .. })
    ));

    // Clonable control handle works independently of &mut player
    let ctrl = player.control();
    let ctrl2 = ctrl.clone();
    assert!(!ctrl.is_playing());
    assert!(matches!(
        ctrl2.pause().await,
        Err(crate::error::AirPlayError::InvalidState { .. })
    ));
}

#[test]
fn test_multiroom_negotiate_group_hires() {
    let mut hires_dev = test_device("hi");
    hires_dev.capabilities.supports_hires_audio = true;
    let mut std_dev = test_device("std");
    std_dev.capabilities.supports_hires_audio = false;

    let mut cfg = crate::AirPlayConfig {
        prefer_hires_audio: true,
        ..Default::default()
    };

    // All hires -> true
    assert!(super::MultiRoomPlayer::negotiate_group_hires(
        &cfg,
        &[hires_dev.clone(), hires_dev.clone()]
    ));
    // Mixed group -> false so all members negotiate 44.1 kHz consistently
    assert!(!super::MultiRoomPlayer::negotiate_group_hires(
        &cfg,
        &[hires_dev.clone(), std_dev.clone()]
    ));
    // Empty -> false
    assert!(!super::MultiRoomPlayer::negotiate_group_hires(&cfg, &[]));

    // Disabled in config -> false even when all speakers support hires
    cfg.prefer_hires_audio = false;
    assert!(!super::MultiRoomPlayer::negotiate_group_hires(
        &cfg,
        &[hires_dev]
    ));
}

#[tokio::test]
async fn test_multiroom_rejects_mixed_address_families_in_ptp_mode() {
    let mut v4_dev = test_device("v4");
    v4_dev.capabilities.airplay2 = true;
    v4_dev.addresses = vec!["192.168.1.10".parse().unwrap()];

    let mut v6_dev = test_device("v6");
    v6_dev.capabilities.airplay2 = true;
    v6_dev.addresses = vec!["fe80::1".parse().unwrap()];

    let mut player = super::MultiRoomPlayer::new(crate::AirPlayConfig {
        timing_protocol: crate::TimingProtocol::Ptp,
        ..Default::default()
    });
    let err = player.connect_all(&[v4_dev, v6_dev]).await.unwrap_err();
    assert!(matches!(
        err,
        crate::error::AirPlayError::InvalidParameter { .. }
    ));
}

#[tokio::test]
async fn test_multiroom_dynamic_add_remove_validation() {
    let player = super::MultiRoomPlayer::new(crate::AirPlayConfig::default());
    let dev = test_device("d1");

    // add_member before connect_all returns InvalidState
    assert!(matches!(
        player.add_member(&dev).await,
        Err(crate::error::AirPlayError::InvalidState { .. })
    ));

    // remove_member on empty group returns DeviceNotFound
    assert!(matches!(
        player.remove_member("d1").await,
        Err(crate::error::AirPlayError::DeviceNotFound { .. })
    ));
}
