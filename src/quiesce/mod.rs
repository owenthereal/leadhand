//! Writer accounting (design E2; D4, D19): whether every process a Claude worker's Bash calls
//! started is accounted for, asked at its handback and again in recovery, before leadhand
//! stages or commits anything of the worker's. No commit happens beside a writer it can't
//! account for.
//!
//! - `census`: what the guard's hook recorded of each call, and of the processes it had;
//! - `transcript`: the calls the worker's transcript shows for the dispatch.

pub mod census;
pub mod transcript;
