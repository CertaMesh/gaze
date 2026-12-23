# Add a custom recognizer for tenant-specific PII

Add a recognizer for tenant data such as order IDs, song names, or account
numbers. A recognizer finds spans; a rule chooses the action. See the
[policy schema](../../reference/policy.md) and [tutorial](../../tutorials/getting-started.md).

## 1. Declare the recognizer and a rule

Add both to `policy.toml`:

<!-- policy-fragment -->
```toml
[[policy.custom_recognizers]]
kind = "regex"
name = "order-id"
class = "custom:order_id"        # lowercase; no Custom(...) syntax
pattern = '\bORD-\d{6,}\b'

[[rule]]
kind = "class"
class = "custom:order_id"
action = "tokenize"              # tokenize keeps it restorable
```

- Use lowercase `custom:<name>`; Rust `Custom(...)` syntax is invalid.
- `action = "tokenize"` emits a restorable token. Use `redact` or `generalize` only when you
  need no restore; both are one-way (see the
  [restore boundary](../../explanation/core/restore-boundary.md)).

## 2. Load the policy and build the pipeline

```rust
use std::collections::HashMap;
use std::path::Path;

use gaze::{Context, LocaleChain, Policy};

let policy = Policy::load(Path::new("policy.toml"))?;
let context = Context {
    dictionaries: HashMap::new(),
    class_map: HashMap::new(),
    fields: Default::default(),
    record_match_kinds: Default::default(),
    record_value_rejections: Default::default(),
};
let rulepacks = Vec::new();
let active_locales = LocaleChain::merge_policy_and_cli(None, None);

let pipeline = gaze_assembly::build_pipeline(
    &policy,
    &context,
    &rulepacks,
    &active_locales,
    None,
)?;
```

`pipeline.redact(...)` tokenizes `ORD-789012`; `Session` restores its original bytes.
This example loads custom recognizers only; load rulepacks too if you need bundled classes.

## Go beyond regex

For a regex recognizer in a rulepack, `reject_match_regex` under
`[recognizers.context]` can refuse a shape based on the complete regex match,
including text outside `capture_groups`. This is a rulepack field, not a
`[[policy.custom_recognizers]]` field. An invalid guard regex fails pipeline
assembly. See the [rulepack reference](../../reference/policy.md#rulepack-recognizers).

- Validators and normalizers: constrain or canonicalize a match (for example, checksum a
  number) without breaking restore. A normalizer must preserve the original byte span; see
  [recognizer normalizers preserve the original span](../../explanation/detection/recognizer-normalizer-spans.md).
- Dictionaries and locale gating: match against a tenant word list, or restrict a
  recognizer to specific locales. See the [policy reference](../../reference/policy.md) and
  the [locale chain](../../explanation/policy/locale-chain.md).

## Protect titles and professions in support tickets

If your support policy treats a title or profession as identifying context, copy
[support-names.toml](support-names.toml) to your machine. In the policy generated
by `gaze setup`, add `paths = ["/absolute/path/to/support-names.toml"]` under
`[policy.rulepacks]` using the file's actual path. Keep `bundled` intact. If `paths`
already exists, append the file to it. Keep tokenization enabled for `name` and
`custom:profession`.

`Anwalt Dr. Erika Beispiel ruft an. Der Anwalt wartet.` becomes
`<Custom:profession_1> <Name_1> ruft an. Der Anwalt wartet.` (session prefixes
omitted). The first token restores `Anwalt Dr.` and the second restores `Erika
Beispiel`. Gaze can replace repeated copies of `Anwalt Dr.` in the same session
without learning `Anwalt` as a separate value.

The rule requires a listed profession, `Dr.`, `Prof.` or `Prof. Dr.`, and two
capitalized name parts on one line. Edit `locale.professions` to change the list.
The rule skips untitled names and single surnames. It can mistake headings for
names or cover only part of a longer name. [Evaluate](../evaluate-annotated-data.md)
both identifying and harmless examples before enabling the file.
