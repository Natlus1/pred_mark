//! Identifiers.
//!
//! Every id is a newtype. A `TokenId` can never be passed where a `ConditionId` is
//! wanted, which matters here because Polymarket's REST API takes both as bare decimal
//! or hex strings and silently returns an empty result for the wrong one.
//!
//! Ids are `Arc<str>` rather than `String`: they are cloned into every event, every
//! journal record, and every map key, so cloning should be a refcount bump.

use std::{fmt, sync::Arc};

use serde::{Deserialize, Serialize};

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Arc<str>);

        impl $name {
            pub fn new(value: impl AsRef<str>) -> Self {
                Self(Arc::from(value.as_ref()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self::new(value)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(Arc::from(value))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        // Ids are long opaque decimal strings; printing them in full in a Debug dump
        // of a large struct is unreadable. Abbreviate to first and last six.
        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                let raw = &*self.0;
                if raw.len() <= 16 {
                    write!(formatter, "{}({raw})", stringify!($name))
                } else {
                    write!(
                        formatter,
                        "{}({}..{})",
                        stringify!($name),
                        &raw[..6],
                        &raw[raw.len() - 6..]
                    )
                }
            }
        }
    };
}

string_id! {
    /// A CLOB outcome token, i.e. an ERC-1155 `positionId`. One per outcome per market,
    /// so a binary market owns exactly two.
    TokenId
}

string_id! {
    /// A CTF condition. Identifies one binary market and owns its YES/NO token pair.
    ConditionId
}

string_id! {
    /// A Gamma event: the container for a set of mutually exclusive markets.
    EventId
}

string_id! {
    /// A venue trade identifier, used to de-duplicate re-delivered fills after a
    /// WebSocket reconnect.
    TradeId
}

string_id! {
    /// The venue's order identifier: the EIP-712 hash of the signed order struct.
    ///
    /// Kept as a string rather than `[u8; 32]` because the venue returns it in several
    /// textual forms and round-tripping through bytes invites a formatting bug in the
    /// one place where a mismatch silently breaks fill correlation.
    OrderHash
}

/// Index of a market within its event, in canonical order (sorted by `ConditionId`).
///
/// Canonical ordering is a correctness requirement, not a cosmetic one: every vector
/// in the risk and planner path is indexed by this, and a plan must be a byte-identical
/// function of its input. Nothing in a decision path may iterate a `HashMap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MarketIndex(pub u16);

/// Index into the resolution state space `Omega`.
///
/// `StateIndex(i) == "market i resolves YES"` for `i < N`. When the event is not
/// exhaustive, `StateIndex(N)` is the catch-all "none of these" state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StateIndex(pub u16);

impl MarketIndex {
    pub fn get(self) -> usize {
        usize::from(self.0)
    }
}

impl StateIndex {
    pub fn get(self) -> usize {
        usize::from(self.0)
    }
}

/// Which side of a binary market a token represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Outcome {
    Yes,
    No,
}

impl Outcome {
    pub fn complement(self) -> Self {
        match self {
            Self::Yes => Self::No,
            Self::No => Self::Yes,
        }
    }

    /// Parses Gamma's outcome labels. Gamma returns `"Yes"`/`"No"` for binary markets
    /// but the casing is not guaranteed across API versions.
    pub fn parse(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "yes" => Some(Self::Yes),
            "no" => Some(Self::No),
            _ => None,
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Yes => "YES",
            Self::No => "NO",
        })
    }
}

/// Order direction.
///
/// Note that on Polymarket `Sell` is only legal for a token already held: there is no
/// shorting. The economically equivalent way to go short YES is to buy NO.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn opposite(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Buy => "BUY",
            Self::Sell => "SELL",
        })
    }
}

/// Our own order identifier, chosen before signing and never reused.
///
/// The `process_nonce` half is load-bearing for reconciliation: it lets us distinguish
/// "an order from a previous run of this bot" (adopt it) from "an order belonging to a
/// different process using the same API key" (refuse to trade and alert, but do *not*
/// cancel it -- cancelling someone else's quotes is worse than not trading).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ClientOrderId {
    pub process_nonce: u64,
    pub counter: u64,
}

impl fmt::Display for ClientOrderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:016x}-{}", self.process_nonce, self.counter)
    }
}

/// Allocates `ClientOrderId`s for one process.
#[derive(Debug)]
pub struct ClientOrderIdSource {
    process_nonce: u64,
    next: u64,
}

impl ClientOrderIdSource {
    pub fn new(process_nonce: u64) -> Self {
        Self {
            process_nonce,
            next: 0,
        }
    }

    pub fn process_nonce(&self) -> u64 {
        self.process_nonce
    }

    pub fn next_id(&mut self) -> ClientOrderId {
        let counter = self.next;
        self.next += 1;
        ClientOrderId {
            process_nonce: self.process_nonce,
            counter,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_cheap_to_clone_and_compare() {
        let token = TokenId::new("71772627544132140586824126381855151743830987860593343955");
        assert_eq!(token.clone(), token);
        assert_eq!(token.as_str().len(), 56);
    }

    #[test]
    fn long_ids_abbreviate_in_debug_output() {
        let token = TokenId::new("71772627544132140586824126381855151743830987860593343955");
        assert_eq!(format!("{token:?}"), "TokenId(717726..343955)");

        let short = TokenId::new("abc");
        assert_eq!(format!("{short:?}"), "TokenId(abc)");
    }

    #[test]
    fn outcome_parses_gamma_labels_case_insensitively() {
        assert_eq!(Outcome::parse("Yes"), Some(Outcome::Yes));
        assert_eq!(Outcome::parse(" no "), Some(Outcome::No));
        assert_eq!(Outcome::parse("Maybe"), None);
        assert_eq!(Outcome::Yes.complement(), Outcome::No);
    }

    #[test]
    fn client_order_ids_are_unique_and_carry_the_process_nonce() {
        let mut source = ClientOrderIdSource::new(0xdead_beef);
        let first = source.next_id();
        let second = source.next_id();

        assert_ne!(first, second);
        assert_eq!(first.process_nonce, second.process_nonce);
        assert_eq!(second.counter, first.counter + 1);
        assert_eq!(first.to_string(), "00000000deadbeef-0");
    }
}
