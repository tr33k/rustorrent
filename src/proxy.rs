//! Reaching hosts through a SOCKS5 proxy (RFC 1928, with RFC 1929 passwords). Names are resolved by the proxy, so
//! looking one up tells nobody else.
use std::io;
use std::net::IpAddr;
use std::str::FromStr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A SOCKS5 proxy, written `socks5://[user:password@]host:port`.
#[derive(Clone, PartialEq, Eq)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    pub auth: Option<(String, String)>,
}

/// The password stays out of logs.
impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let user = self.auth.as_ref().map(|(u, _)| format!("{u}:***@")).unwrap_or_default();
        write!(f, "socks5://{user}{}:{}", self.host, self.port)
    }
}

impl FromStr for Proxy {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = "expected socks5://[user:password@]host:port";
        let rest = s.strip_prefix("socks5://").or_else(|| s.strip_prefix("socks5h://")).ok_or(bad)?;
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (auth, at) = match rest.rsplit_once('@') {
            Some((a, at)) => {
                let (user, password) = a.split_once(':').ok_or(bad)?;
                if user.is_empty() || user.len() > 255 || password.len() > 255 {
                    return Err("the proxy user name and password must be at most 255 bytes");
                }
                (Some((user.to_string(), password.to_string())), at)
            }
            None => (None, rest),
        };
        let (host, port) = at.rsplit_once(':').ok_or(bad)?;
        let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        let port = port.parse().ok().filter(|&p| p != 0).ok_or(bad)?;
        if host.is_empty() {
            return Err(bad);
        }
        Ok(Proxy { host: host.to_string(), port, auth })
    }
}

fn refused(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionRefused, why.into())
}

impl Proxy {
    /// A connection to `host:port` made by the proxy. `host` is a name or an address.
    pub async fn connect(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        let mut s = TcpStream::connect((self.host.as_str(), self.port)).await?;
        s.set_nodelay(true).ok();
        // with a password set, offer only that: never fall back to going in unauthenticated
        let method = if self.auth.is_some() { 2 } else { 0 };
        s.write_all(&[5, 1, method]).await?;
        let mut chosen = [0; 2];
        s.read_exact(&mut chosen).await?;
        if chosen != [5, method] {
            return Err(refused("the proxy does not accept our way of signing in"));
        }
        if let Some((user, password)) = &self.auth {
            let mut m = vec![1, user.len() as u8];
            m.extend_from_slice(user.as_bytes());
            m.push(password.len() as u8);
            m.extend_from_slice(password.as_bytes());
            s.write_all(&m).await?;
            let mut ok = [0; 2];
            s.read_exact(&mut ok).await?;
            if ok[1] != 0 {
                return Err(refused("the proxy refused the user name or password"));
            }
        }
        let mut m = vec![5, 1, 0];
        match host.parse::<IpAddr>() {
            Ok(IpAddr::V4(a)) => {
                m.push(1);
                m.extend_from_slice(&a.octets());
            }
            Ok(IpAddr::V6(a)) => {
                m.push(4);
                m.extend_from_slice(&a.octets());
            }
            Err(_) => {
                m.push(3);
                m.push(u8::try_from(host.len()).map_err(|_| refused("host name too long"))?);
                m.extend_from_slice(host.as_bytes());
            }
        }
        m.extend_from_slice(&port.to_be_bytes());
        s.write_all(&m).await?;
        let mut head = [0; 4];
        s.read_exact(&mut head).await?;
        if head[0] != 5 || head[1] != 0 {
            return Err(refused(format!("the proxy could not connect (code {})", head[1])));
        }
        // the address it connected from follows, and has to be read off the stream
        let rest = match head[3] {
            1 => 4,
            4 => 16,
            3 => usize::from(s.read_u8().await?),
            _ => return Err(refused("the proxy sent a malformed reply")),
        };
        let mut skip = [0; 257];
        s.read_exact(&mut skip[..rest + 2]).await?;
        Ok(s)
    }
}

/// Does `host`, as written, name the machine or link the connection starts from? Through a proxy that is all there
/// is to go on: the name is not resolved here.
pub(crate) fn names_local(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.parse().is_ok_and(crate::tracker::is_local_service)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_read_and_passwords_are_not_printed() {
        let p: Proxy = "socks5://me:s3cret@[::1]:1080".parse().unwrap();
        assert_eq!((p.host.as_str(), p.port), ("::1", 1080));
        assert_eq!(p.auth, Some(("me".into(), "s3cret".into())));
        assert!(!format!("{p:?}").contains("s3cret"));
        assert_eq!("socks5h://example.org:9".parse::<Proxy>().unwrap().auth, None);
        for bad in ["http://h:1", "socks5://h", "socks5://:1", "socks5://h:0", "socks5://user@h:1"] {
            assert!(bad.parse::<Proxy>().is_err(), "{bad}");
        }
    }
}
