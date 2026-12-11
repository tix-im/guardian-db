//! `merge`: union of several envelopes.

use crate::envelope::Envelope;
use crate::{Outcome, Result};
use clap::Args;
use std::path::PathBuf;

#[derive(Debug, Args)]
pub struct MergeArgs {
    /// Envelopes to merge; run, build and host are taken from the first.
    #[arg(required = true, value_name = "FILE")]
    pub files: Vec<PathBuf>,
    /// Let later files replace benchmarks of the same name instead of failing.
    #[arg(long)]
    pub allow_overwrite: bool,
}

pub fn run(args: &MergeArgs) -> Result<Outcome> {
    let mut files = args.files.iter();
    let first = files.next().ok_or("nothing to merge")?;
    let mut merged = Envelope::read(first)?;
    for path in files {
        merge_into(&mut merged, Envelope::read(path)?, args.allow_overwrite)
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(Outcome::ok(merged))
}

fn merge_into(target: &mut Envelope, other: Envelope, allow_overwrite: bool) -> Result<()> {
    let names: std::collections::BTreeSet<_> =
        other.bmf.keys().chain(other.details.keys()).collect();
    for name in names {
        let exists = target.bmf.contains_key(name) || target.details.contains_key(name);
        if exists && !allow_overwrite {
            return Err(format!(
                "benchmark `{name}` is already present (use --allow-overwrite to replace it)"
            )
            .into());
        }
        // Drop both halves, so results and details always come from the same run.
        target.bmf.remove(name);
        target.details.remove(name);
    }
    target.bmf.extend(other.bmf);
    target.details.extend(other.details);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::GlobalArgs;
    use crate::envelope::Metric;
    use serde_json::json;

    fn envelope(name: &str, value: f64) -> Envelope {
        let mut envelope = Envelope::capture(&GlobalArgs::default(), &[]).unwrap();
        envelope.set(name, "latency", Metric::new(value));
        envelope.details.insert(name.to_string(), json!(value));
        envelope
    }

    #[test]
    fn union_and_conflict() {
        let mut target = envelope("a", 1.0);
        let id = target.run.id.clone();
        merge_into(&mut target, envelope("b", 2.0), false).unwrap();
        assert_eq!(target.bmf.len(), 2);
        assert_eq!(target.details.len(), 2);
        assert_eq!(target.run.id, id);

        assert!(merge_into(&mut target, envelope("a", 3.0), false).is_err());
        assert_eq!(target.bmf["a"]["latency"].value, 1.0);

        merge_into(&mut target, envelope("a", 3.0), true).unwrap();
        assert_eq!(target.bmf["a"]["latency"].value, 3.0);
        assert_eq!(target.details["a"], json!(3.0));
    }
}
