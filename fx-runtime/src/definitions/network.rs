use {
    std::{
        error::Error,
        net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
        sync::Arc,
        time::Duration,
    },
    ipnet::{IpNet, Ipv4Net, Ipv6Net},
    thiserror::Error,
    super::config::NetworkConfig,
};

#[derive(Debug, Error)]
#[error("request denied by network policy")]
struct NetworkPolicyDeniedError;

pub(crate) fn is_network_policy_denied(err: &(dyn Error + 'static)) -> bool {
    std::iter::successors(Some(err), |&e| e.source()).any(|e| e.is::<NetworkPolicyDeniedError>())
}

#[derive(Debug, Error)]
pub(crate) enum NetworkConfigError {
    #[error("invalid network rule: {0}")]
    InvalidRule(String),
}

#[derive(Debug, Clone)]
enum NetworkRule {
    Public,
    Private,
    Cidr(IpNet),
}

impl NetworkRule {
    fn parse(raw: &str) -> Result<Self, NetworkConfigError> {
        match raw {
            "public" => Ok(Self::Public),
            "private" => Ok(Self::Private),
            _ => {
                if let Ok(net) = raw.parse::<IpNet>() {
                    Ok(Self::Cidr(canonicalize_net(net)))
                } else if let Ok(ip) = raw.parse::<IpAddr>() {
                    Ok(Self::Cidr(IpNet::from(canonicalize_ip(ip))))
                } else {
                    Err(NetworkConfigError::InvalidRule(raw.to_owned()))
                }
            }
        }
    }

    fn matches(&self, ip: IpAddr) -> bool {
        match self {
            Self::Public => is_public_ip(ip),
            Self::Private => !is_public_ip(ip),
            Self::Cidr(net) => net.contains(&ip),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct NetworkPolicy {
    allow: Vec<NetworkRule>,
    deny: Vec<NetworkRule>,
}

impl NetworkPolicy {
    pub(crate) fn from_config(config: Option<&NetworkConfig>) -> Result<Self, NetworkConfigError> {
        let allow = match config.and_then(|c| c.allow.as_ref()) {
            Some(rules) => rules.iter().map(|r| NetworkRule::parse(r)).collect::<Result<Vec<_>, _>>()?,
            None => vec![NetworkRule::Public],
        };
        let deny = match config.and_then(|c| c.deny.as_ref()) {
            Some(rules) => rules.iter().map(|r| NetworkRule::parse(r)).collect::<Result<Vec<_>, _>>()?,
            None => Vec::new(),
        };
        Ok(Self { allow, deny })
    }

    pub(crate) fn is_allowed(&self, ip: IpAddr) -> bool {
        let ip = canonicalize_ip(ip);
        self.allow.iter().any(|rule| rule.matches(ip))
            && !self.deny.iter().any(|rule| rule.matches(ip))
    }

    pub(crate) fn check_url(&self, url: &reqwest::Url) -> bool {
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        let Some(host) = url.host_str() else {
            return false;
        };
        let bare = host.strip_prefix('[').and_then(|v| v.strip_suffix(']')).unwrap_or(host);
        if let Ok(ip) = bare.parse::<IpAddr>() {
            return self.is_allowed(ip);
        }
        true
    }

    pub(crate) fn build_http_client(&self) -> Result<reqwest::Client, reqwest::Error> {
        let redirect_policy = self.clone();
        reqwest::ClientBuilder::new()
            .connect_timeout(Duration::from_secs(1))
            .dns_resolver(Arc::new(NetworkPolicyResolver {
                policy: self.clone(),
            }))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 10 {
                    attempt.error("too many redirects")
                } else if !redirect_policy.check_url(attempt.url()) {
                    attempt.error(NetworkPolicyDeniedError)
                } else {
                    attempt.follow()
                }
            }))
            .build()
    }
}

struct NetworkPolicyResolver {
    policy: NetworkPolicy,
}

impl reqwest::dns::Resolve for NetworkPolicyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy.clone();
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| Box::new(err) as Box<dyn Error + Send + Sync>)?;
            let allowed: Vec<SocketAddr> = addrs.filter(|addr| policy.is_allowed(addr.ip())).collect();
            if allowed.is_empty() {
                return Err(Box::new(NetworkPolicyDeniedError) as Box<dyn Error + Send + Sync>);
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn canonicalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

fn canonicalize_net(net: IpNet) -> IpNet {
    match net {
        IpNet::V6(v6) if v6.prefix_len() >= 96 => match v6.addr().to_ipv4_mapped() {
            Some(v4) => IpNet::V4(Ipv4Net::new_assert(v4, v6.prefix_len() - 96)),
            None => IpNet::V6(v6),
        },
        other => other,
    }
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !(v4.is_private()
            || v4.is_loopback()
            || v4.is_link_local()
            || v4.is_broadcast()
            || v4.is_documentation()
            || v4.is_unspecified()
            || v4.is_multicast()
            || [
                Ipv4Net::new_assert(Ipv4Addr::new(0, 0, 0, 0), 8),
                Ipv4Net::new_assert(Ipv4Addr::new(100, 64, 0, 0), 10),
                Ipv4Net::new_assert(Ipv4Addr::new(192, 0, 0, 0), 24),
                Ipv4Net::new_assert(Ipv4Addr::new(198, 18, 0, 0), 15),
                Ipv4Net::new_assert(Ipv4Addr::new(240, 0, 0, 0), 4),
            ]
            .iter()
            .any(|net| net.contains(&v4))),
        IpAddr::V6(v6) => !(v6.is_loopback()
            || v6.is_unspecified()
            || v6.is_multicast()
            || v6.is_unique_local()
            || v6.is_unicast_link_local()
            || [
                Ipv6Net::new_assert(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 64),
                Ipv6Net::new_assert(Ipv6Addr::new(0x0064, 0xff9b, 0, 0, 0, 0, 0, 0), 96),
                Ipv6Net::new_assert(Ipv6Addr::new(0x0064, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
                Ipv6Net::new_assert(Ipv6Addr::new(0x0100, 0, 0, 0, 0, 0, 0, 0), 64),
                Ipv6Net::new_assert(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 0), 32),
            ]
            .iter()
            .any(|net| net.contains(&v6))),
    }
}
