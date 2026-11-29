//! BIP 21 URIs with a BIP 77 `pj=` endpoint, and the relay setting.

use bitcoin::{Address, Amount, Network};
use payjoin::{PjParam, PjUri, Uri, Url};

/// A payable payjoin target, network-checked.
#[derive(Clone, Debug)]
pub struct PayjoinTarget {
    pub uri: String,
    pub address: Address,
    pub amount: Option<Amount>,
    pub(crate) pj_uri: PjUri,
}

impl PayjoinTarget {
    /// The BIP 77 v2 parameters (endpoint, receiver key, OHTTP keys, expiry).
    pub(crate) fn pj_param(&self) -> Option<payjoin::uri::v2::PjParam> {
        #[allow(unreachable_patterns, irrefutable_let_patterns)]
        match self.pj_uri.extras().pj_param() {
            PjParam::V2(p) => Some(p.clone()),
            _ => None,
        }
    }
}

/// Parse a `bitcoin:` URI. `Ok(None)`: a valid BIP 21 URI without a usable
/// BIP 77 endpoint (no `pj=`, or a BIP 78 v1 endpoint this sender can't pay),
/// which the caller sends as an ordinary on-chain payment.
pub fn parse_payjoin_uri(s: &str, network: Network) -> Result<Option<PayjoinTarget>, String> {
    let s = s.trim();
    if !s.to_ascii_lowercase().starts_with("bitcoin:") {
        return Ok(None);
    }
    let unchecked = Uri::try_from(s).map_err(|e| format!("not a valid bitcoin: URI: {e}"))?;
    let checked =
        unchecked.require_network(network).map_err(|e| format!("this payment request is not for {network}: {e}"))?;
    let address = checked.address().clone();
    let amount = checked.amount();
    let Ok(pj_uri) = checked.check_pj_supported() else { return Ok(None) };
    let target = PayjoinTarget { uri: s.to_string(), address, amount, pj_uri };
    Ok(target.pj_param().map(|_| target))
}

/// Validate the user's OHTTP relay: an origin only, `https`, or plain
/// `http` on a loopback host (the regtest harness).
pub fn relay_url(s: &str) -> Result<Url, String> {
    let url = Url::parse(s.trim()).map_err(|e| format!("invalid relay URL: {e}"))?;
    let host = url.host_str();
    let loopback = host == "localhost" || host == "127.0.0.1" || host == "[::1]";
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => return Err("the relay must use https (plain http only on localhost)".into()),
    }
    if url.path() != "/" && !url.path().is_empty() || url.query().is_some() || url.fragment().is_some() {
        return Err("give the relay as an origin only, e.g. https://relay.example".into());
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_bip21_is_not_payjoin() {
        let r =
            parse_payjoin_uri("bitcoin:bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080?amount=0.001", Network::Regtest);
        assert!(r.unwrap().is_none());
        assert!(parse_payjoin_uri("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080", Network::Regtest).unwrap().is_none());
    }

    #[test]
    fn wrong_network_is_an_error() {
        let r = parse_payjoin_uri("bitcoin:bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4", Network::Regtest);
        assert!(r.is_err());
    }

    #[test]
    fn relay_rules() {
        assert!(relay_url("https://pj.bobspacebkk.com").is_ok());
        assert!(relay_url("http://127.0.0.1:18091").is_ok());
        assert!(relay_url("http://relay.example").is_err());
        assert!(relay_url("https://relay.example/path").is_err());
        assert!(relay_url("https://relay.example/?a=b").is_err());
        assert!(relay_url("ftp://relay.example").is_err());
    }
}
