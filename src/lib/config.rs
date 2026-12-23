use std::env;
use std::net::Ipv4Addr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoConfig {
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub bitrate: u32,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            fps: 60,
            width: 1920,
            height: 1080,
            bitrate: 10_000_000,
        }
    }
}

impl VideoConfig {
    pub fn from_env() -> Self {
        Self {
            fps: env_u32("CASTPLUS_FPS", 60, 15, 60),
            width: env_u32("CASTPLUS_WIDTH", 1920, 640, 3840),
            height: env_u32("CASTPLUS_HEIGHT", 1080, 360, 2160),
            bitrate: env_u32("CASTPLUS_BITRATE", 10_000_000, 500_000, 20_000_000),
        }
    }

    pub fn clamped(self) -> Self {
        Self {
            fps: self.fps.clamp(15, 60),
            width: self.width.clamp(640, 3840),
            height: self.height.clamp(360, 2160),
            bitrate: self.bitrate.clamp(500_000, 20_000_000),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub display_name: String,
    pub product_name: String,
    pub package_name: String,
}

impl DeviceIdentity {
    pub fn platform_default(display_name: impl Into<String>) -> Self {
        Self {
            display_name: display_name.into(),
            product_name: default_product_name().into(),
            package_name: default_package_name().into(),
        }
    }
}

impl Default for DeviceIdentity {
    fn default() -> Self {
        Self::platform_default(default_display_name())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverConfig {
    pub local_ip: Ipv4Addr,
    pub phone_ip: Ipv4Addr,
    pub discovery_prefix: Option<u8>,
    pub identity: DeviceIdentity,
    pub video: VideoConfig,
}

impl ReceiverConfig {
    pub fn new(local_ip: Ipv4Addr, phone_ip: Ipv4Addr) -> Self {
        Self {
            local_ip,
            phone_ip,
            discovery_prefix: None,
            identity: DeviceIdentity::default(),
            video: VideoConfig::default(),
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let invalid = |ip: Ipv4Addr| ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast();
        if let Some(prefix) = self.discovery_prefix {
            if !(1..=30).contains(&prefix)
                || invalid(self.local_ip)
                || self.local_ip.is_loopback()
                || !self.phone_ip.is_unspecified()
            {
                return Err("automatic discovery requires a LAN address and prefix length 1–30");
            }
        } else if invalid(self.local_ip) || invalid(self.phone_ip) || self.local_ip == self.phone_ip {
            return Err("PC and phone must have distinct unicast IPv4 addresses");
        }
        let name = &self.identity.display_name;
        if name.trim().is_empty() || name.len() > 63 || name.chars().any(char::is_control) {
            return Err("display name must contain 1–63 UTF-8 bytes and no control characters");
        }
        Ok(())
    }
}

pub fn default_display_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "CastPlus Windows"
    } else if cfg!(target_os = "macos") {
        "CastPlus macOS"
    } else if cfg!(target_os = "linux") {
        "CastPlus Linux"
    } else {
        "CastPlus Receiver"
    }
}

pub fn default_product_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        "CastPlus"
    }
}

pub fn default_package_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "org.castplus.windows"
    } else if cfg!(target_os = "macos") {
        "org.castplus.macos"
    } else if cfg!(target_os = "linux") {
        "org.castplus.linux"
    } else {
        "org.castplus.receiver"
    }
}

fn env_u32(name: &str, default: u32, min: u32, max: u32) -> u32 {
    env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map(|v| v.clamp(min, max))
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_addresses_and_display_name() {
        let mut config = ReceiverConfig::new(
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(192, 168, 1, 20),
        );
        assert!(config.validate().is_ok());

        config.phone_ip = config.local_ip;
        assert!(config.validate().is_err());

        config.phone_ip = Ipv4Addr::new(192, 168, 1, 20);
        config.identity.display_name = "   ".into();
        assert!(config.validate().is_err());

        config.identity.display_name = "a".repeat(64);
        assert!(config.validate().is_err());

        config.identity.display_name = "bad\nname".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn clamps_video_config_to_protocol_bounds() {
        let clamped = VideoConfig {
            fps: 120,
            width: 320,
            height: 4320,
            bitrate: 100,
        }
        .clamped();
        assert_eq!(
            clamped,
            VideoConfig {
                fps: 60,
                width: 640,
                height: 2160,
                bitrate: 500_000,
            }
        );
    }
}
