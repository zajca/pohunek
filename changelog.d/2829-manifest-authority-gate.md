---
kind: changed
---
A runtime package whose detection manifest declares `[program_status] authority_from` or has a rule with `below_authority = true` without listing `program-status-gate-v1` in `requires` is now refused at install with `runtime_feature_unsupported` naming `detect_manifest`, the same refusal an older core gives a package that lists the feature (an explicit `below_authority = false` needs no feature). The gate keys are owned by the feature in the loader, not only on paper; the index admission floor rules for the two keys stay, since a 0.40.x core still faults the manifest before it can judge `requires`. No published archive uses either key, and the core Pi, Claude and Codex packages already list the feature. ([#2829](https://github.com/zajca/pohunek/issues/2829))
