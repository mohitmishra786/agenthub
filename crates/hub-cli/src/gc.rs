//! Use each owner's sweep and locks. Missing roots are not an invitation to initialize them.
use anyhow::Result;
use hub_schema::Config;
use hub_store::Upkeep;
use memcage_cache::{lru, mount::CacheRoot};
use memcage_lease::{
    process_group::DEFAULT_GRACE,
    reaper,
    store::{LeaseStore, StateDir},
};
use serde_json::{Value, json};

pub fn run(plan: Upkeep) -> Result<Value> {
    let dry = plan.dry;
    let cfg = Config::inspect(Config::location()?)?;
    let present = cfg.home.join("state.db").try_exists()?;
    // A preview must not upgrade the store, which its daemon may still use.
    let outdated = present && dry && !hub_store::Store::current(&cfg.home)?;
    let archive = if outdated {
        json!({"expired":0,"vacuum":{"requested":plan.vacuum,"skipped":true},
            "pack":{"requested":plan.pack,"skipped":true}})
    } else if present {
        hub_store::Store::open(&cfg.home)?.maintain(Upkeep {
            days: plan.days.or(cfg.retention_days),
            ..plan
        })?
    } else {
        json!({"expired":0,"vacuum":{"requested":plan.vacuum,"skipped":true},
            "pack":{"requested":plan.pack,"skipped":true}})
    };
    let path = StateDir::default_path()?;
    let mut orphans = json!({"skipped":true});
    let mut scratch = json!({"skipped":true});
    if path.join("leases.db").try_exists()? {
        let state = StateDir::open(path)?;
        let mut leases = hub_capsule::lease::registry()?;
        let report = reaper::sweep_orphans(&mut leases, DEFAULT_GRACE, dry)?;
        let keep = leases
            .list()?
            .into_iter()
            .map(|r| r.handle.lease_id)
            .filter(|id| !dry || !(report.reaped.contains(id) || report.gone.contains(id)))
            .collect::<Vec<_>>();
        let swept = state.sweep_scratch(&keep, dry)?;
        if !dry {
            hub_capsule::lease::reconcile(&cfg.home, &leases)?;
        }
        orphans = json!({"reaped":report.reaped.len(),"gone":report.gone.len(),
            "unverified":report.unverified.len(),"supervised":report.supervised.len()});
        scratch = json!({"removed":swept.len()});
    }
    let root = CacheRoot::default_path()?;
    let cache = if root.try_exists()? {
        let report = lru::sweep(&CacheRoot::open(&root)?, lru::DEFAULT_CAP_BYTES, dry)?;
        json!({"cap_bytes":lru::DEFAULT_CAP_BYTES,"total_bytes":report.total_bytes,
            "evicted":report.evicted.len(),"freed_bytes":report.freed_bytes(),"in_use":report.in_use.len()})
    } else {
        json!({"skipped":true})
    };
    Ok(
        json!({"dry_run":dry,"vacuum":archive["vacuum"],"pack":archive["pack"],
        "expired_blobs":archive["expired"],
        "archive":{"skipped":!present||outdated,"needs_upgrade":outdated,"expired_blobs":archive["expired"]},
        "orphans":orphans,"scratch":scratch,"cache":cache}),
    )
}
