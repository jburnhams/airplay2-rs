//! mDNS device discovery for `AirPlay` devices

/// RAOP service advertisement
pub mod advertiser;
mod browser;
pub mod parser;
/// RAOP discovery logic
pub mod raop;
#[cfg(test)]
mod tests;

use std::time::Duration;

pub use browser::{DeviceBrowser, DeviceFilter, DiscoveryEvent, DiscoveryOptions};
use futures::Stream;
pub use parser::parse_txt_records;

use crate::error::AirPlayError;
use crate::types::{AirPlayConfig, AirPlayDevice};

/// Service type for `AirPlay` discovery
pub const AIRPLAY_SERVICE_TYPE: &str = "_airplay._tcp.local.";

pub use raop::RAOP_SERVICE_TYPE;

/// Discover `AirPlay` devices continuously
///
/// Returns a stream that yields devices as they are discovered.
/// The stream continues until dropped.
///
/// # Example
///
/// ```rust,no_run
/// use airplay2::discovery::{DiscoveryEvent, discover};
/// use futures::StreamExt;
///
/// # async fn example() -> Result<(), airplay2::AirPlayError> {
/// let mut devices = discover()?;
///
/// while let Some(event) = devices.next().await {
///     match event {
///         DiscoveryEvent::Added(device) => {
///             println!("Found: {}", device.name);
///         }
///         DiscoveryEvent::Removed(device_id) => {
///             println!("Lost: {}", device_id);
///         }
///         _ => {}
///     }
/// }
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns an error if the mDNS daemon cannot be initialized.
pub fn discover() -> Result<impl Stream<Item = DiscoveryEvent> + 'static, AirPlayError> {
    let browser = DeviceBrowser::new(&AirPlayConfig::default());
    browser.browse()
}

/// Discover devices with custom configuration
///
/// # Errors
///
/// Returns an error if the mDNS daemon cannot be initialized.
pub fn discover_with_config(
    config: &AirPlayConfig,
) -> Result<impl Stream<Item = DiscoveryEvent> + 'static, AirPlayError> {
    let browser = DeviceBrowser::new(config);
    browser.browse()
}

/// Discover devices with custom options
///
/// # Errors
///
/// Returns an error if the mDNS daemon cannot be initialized.
pub fn discover_with_options(
    options: DiscoveryOptions,
) -> Result<impl Stream<Item = DiscoveryEvent> + 'static, AirPlayError> {
    let browser = DeviceBrowser::with_options(options);
    browser.browse()
}

/// Find a specific device by name (case-insensitive) and return as soon as it resolves
/// with a routable address, rather than waiting for the full scan timeout.
///
/// # Errors
///
/// Returns an error if the mDNS daemon cannot be initialized.
pub async fn find_device(
    name: &str,
    timeout: Duration,
) -> Result<Option<AirPlayDevice>, AirPlayError> {
    use futures::StreamExt;

    let browser = DeviceBrowser::new(&AirPlayConfig::default());
    let stream = browser.browse()?;
    let deadline = tokio::time::Instant::now() + timeout;

    tokio::pin!(stream);
    let mut best: Option<AirPlayDevice> = None;

    loop {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => {
                break;
            }
            event = stream.next() => {
                match event {
                    Some(DiscoveryEvent::Added(device) | DiscoveryEvent::Updated(device)) => {
                        if device.name.eq_ignore_ascii_case(name) {
                            let has_routable = device.addresses.iter().any(|a| match a {
                                std::net::IpAddr::V4(v4) => !v4.is_link_local(),
                                std::net::IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
                            });
                            let ready = has_routable
                                && device.port != 0
                                && device.capabilities.raw_features != 0;
                            best = Some(device);
                            if ready {
                                break;
                            }
                        }
                    }
                    Some(DiscoveryEvent::Removed(_)) => {}
                    None => break,
                }
            }
        }
    }

    Ok(best)
}

/// Scan for devices with timeout
///
/// Performs a one-shot scan and returns all discovered devices.
///
/// # Arguments
///
/// * `timeout` - How long to scan for devices
///
/// # Example
///
/// ```rust,no_run
/// use std::time::Duration;
///
/// use airplay2::discovery::scan;
///
/// # async fn example() -> Result<(), airplay2::AirPlayError> {
/// let devices = scan(Duration::from_secs(5)).await?;
///
/// for device in devices {
///     println!("{}: {}", device.name, device.address());
/// }
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns an error if the mDNS daemon cannot be initialized.
pub async fn scan(timeout: Duration) -> Result<Vec<AirPlayDevice>, AirPlayError> {
    scan_with_config(timeout, AirPlayConfig::default()).await
}

/// Scan for devices with custom configuration
///
/// # Errors
///
/// Returns an error if the mDNS daemon cannot be initialized.
pub async fn scan_with_config(
    timeout: Duration,
    config: AirPlayConfig,
) -> Result<Vec<AirPlayDevice>, AirPlayError> {
    use std::collections::HashMap;

    use futures::StreamExt;

    let browser = DeviceBrowser::new(&config);
    let stream = browser.browse()?;

    let mut devices: HashMap<String, AirPlayDevice> = HashMap::new();

    // Use timeout
    let deadline = tokio::time::Instant::now() + timeout;

    tokio::pin!(stream);

    loop {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => {
                break;
            }
            event = stream.next() => {
                match event {
                    Some(DiscoveryEvent::Added(device) | DiscoveryEvent::Updated(device)) => {
                        devices.insert(device.id.clone(), device);
                    }
                    Some(DiscoveryEvent::Removed(id)) => {
                        devices.remove(&id);
                    }
                    None => break,
                }
            }
        }
    }

    Ok(devices.into_values().collect())
}

/// Scan for devices with custom options
///
/// # Errors
///
/// Returns an error if the mDNS daemon cannot be initialized.
pub async fn scan_with_options(
    options: DiscoveryOptions,
) -> Result<Vec<AirPlayDevice>, AirPlayError> {
    use std::collections::HashMap;

    use futures::StreamExt;

    let timeout = options.timeout;
    let browser = DeviceBrowser::with_options(options);
    let stream = browser.browse()?;

    let mut devices: HashMap<String, AirPlayDevice> = HashMap::new();
    let deadline = tokio::time::Instant::now() + timeout;

    tokio::pin!(stream);

    loop {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => {
                break;
            }
            event = stream.next() => {
                match event {
                    Some(DiscoveryEvent::Added(device) | DiscoveryEvent::Updated(device)) => {
                        devices.insert(device.id.clone(), device);
                    }
                    Some(DiscoveryEvent::Removed(id)) => {
                        devices.remove(&id);
                    }
                    None => break,
                }
            }
        }
    }

    Ok(devices.into_values().collect())
}
