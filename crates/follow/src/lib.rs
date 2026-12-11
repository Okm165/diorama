//! `diorama-follow` — the tape every venue sim shares: followed from the
//! real venue, and served to the sim's own clients ([`serve`]).
//!
//! A venue sim follows its real venue's market data the way a client of the
//! venue does: one websocket session to the venue's stream, its subscriptions
//! kept equal to what the sim wants, every frame folded into the sim's cache,
//! and every request counted against the upstream IP's one meter
//! (`diorama_market::meter`): the connections, the subscriptions and the
//! client messages, as the venue publishes its limits. What differs between
//! venues is the wire, and only the wire: [`stream::Protocol`] is implemented
//! once per venue in its adapter (its subscribe and ping frames, how a push
//! decodes and folds, which streams it wants). The rest is one
//! implementation: what a socket carries and the requests that bring it to
//! what is wanted ([`stream::Socket`], pure), and the session that connects,
//! rotates endpoints, keeps the deadlines and backs off ([`session::Follower`],
//! the IO).
//!
//! What is wanted is by demand ([`interest`]): a market's streams are carried
//! while someone needs it, and a stream the venue refused waits out a
//! cooldown.
//!
//! REST stays each venue's for its listing and a resync; its reads spend from
//! the same meter, as the follower. A read a sim has no tape of its own for
//! is the venue's own answer, relayed through one cache with its age stated
//! ([`relay`]), spending only what the follower's reserve leaves.
pub mod error;
pub mod funding;
pub mod interest;
pub mod metrics;
pub mod relay;
pub mod serve;
pub mod session;
pub mod stream;

pub use error::StreamError;
pub use session::Follower;
pub use stream::{plan, Event, Frame, Handled, Keepalive, Op, Protocol, Socket};
