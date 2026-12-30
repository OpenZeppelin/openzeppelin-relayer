//! End-to-end behaviour scenarios on the local stack.
//!
//! Each test states one promise the relayer makes to its users and checks it on
//! the chain, not only through the API. `tests/integration/controls/` holds a
//! patch per promise that breaks it, to prove the scenario notices.

mod delivery;
mod in_flight;
mod outages;
mod plugins;
mod policies;
mod signatures;
mod webhooks;
