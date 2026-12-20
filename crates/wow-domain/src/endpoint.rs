use serde::{Deserialize, Serialize};
use std::net::Ipv6Addr;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    pub fn new(host: impl Into<String>, port: u16) -> Result<Self, &'static str> {
        let host = host.into();
        let host = host.trim();
        if host.is_empty() {
            return Err("host is empty");
        }
        if port == 0 {
            return Err("port must be non-zero");
        }
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }
    pub fn authority(&self) -> String {
        let host = self.host.trim();
        // IPv6 zone IDs (e.g. %en0) are valid in socket authorities but are
        // not part of Ipv6Addr. Leave already-bracketed inputs alone.
        let address = host.split_once('%').map_or(host, |(address, _)| address);
        if address.parse::<Ipv6Addr>().is_ok() {
            format!("[{host}]:{}", self.port)
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_ipv6_and_hostname_whitespace_format_correctly() {
        assert_eq!(
            Endpoint::new(" fe80::1%en0 ", 80).unwrap().authority(),
            "[fe80::1%en0]:80"
        );
        assert_eq!(Endpoint::new("[::1]", 80).unwrap().authority(), "[::1]:80");
        assert_eq!(
            Endpoint::new(" localhost ", 80).unwrap().authority(),
            "localhost:80"
        );
    }

    #[test]
    fn ipv6_is_bracketed() {
        let e = Endpoint::new("::1", 8085).unwrap();
        assert_eq!(e.authority(), "[::1]:8085");
    }
}
