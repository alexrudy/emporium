use std::net::SocketAddr;

use hyperdriver::stream::bind::{BindAddr, ParseBindAddrError};
use serde::{Deserialize as _, Deserializer, de::Error as _};

/// Parse an address to [`bind`](crate::bind), which may leave out `ip/`.
///
/// `127.0.0.1:3000` means `ip/127.0.0.1:3000`, so that configuration written
/// for a [`SocketAddr`] still works. Anything else must name its protocol.
pub fn parse_address(address: &str) -> Result<BindAddr, ParseBindAddrError> {
    match address.parse::<SocketAddr>() {
        Ok(address) => Ok(BindAddr::Ip(address)),
        Err(_) => address.parse(),
    }
}

/// Deserialize an address from a string, as [`parse_address`] does.
///
/// ```
/// #[derive(serde::Deserialize)]
/// struct Config {
///     #[serde(deserialize_with = "web_server::deserialize_address")]
///     address: web_server::BindAddr,
/// }
/// ```
pub fn deserialize_address<'de, D>(deserializer: D) -> Result<BindAddr, D::Error>
where
    D: Deserializer<'de>,
{
    let address = String::deserialize(deserializer)?;
    parse_address(&address).map_err(D::Error::custom)
}

#[cfg(test)]
mod tests {
    use serde::de::{IntoDeserializer as _, value};

    use super::*;

    fn deserialize(address: &str) -> Result<BindAddr, value::Error> {
        deserialize_address(address.into_deserializer())
    }

    #[test]
    fn the_ip_protocol_is_optional() {
        for (bare, full) in [
            ("127.0.0.1:3000", "ip/127.0.0.1:3000"),
            ("[::1]:3000", "ip/[::1]:3000"),
        ] {
            let expected: BindAddr = full.parse().unwrap();
            assert_eq!(deserialize(bare).unwrap(), expected);
            assert_eq!(deserialize(full).unwrap(), expected);
        }
    }

    #[test]
    fn other_protocols_are_unchanged() {
        for address in ["unix//run/app.sock", "systemd/app.socket", "if/eth0:3000"] {
            assert_eq!(deserialize(address).unwrap(), address.parse().unwrap());
        }
    }

    #[test]
    fn a_bad_address_says_why() {
        for address in ["localhost:3000", "127.0.0.1", "tcp/127.0.0.1:3000"] {
            let expected = address.parse::<BindAddr>().unwrap_err().to_string();
            assert_eq!(deserialize(address).unwrap_err().to_string(), expected);
        }
    }
}
