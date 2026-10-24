# Licensing

This repository holds several products under two policies.

| Directory       | License                                                                              |
| --------------- | ------------------------------------------------------------------------------------ |
| `platform/`     | Proprietary. All rights reserved. No license is granted. See `platform/LICENSE`.     |
| `blueprint/`    | Proprietary. All rights reserved. No license is granted. See `blueprint/LICENSE`.    |
| Everything else | MIT or Apache-2.0, at the licensee's option. See `LICENSE-MIT` and `LICENSE-APACHE`. |

Open products must never depend on `platform/` or copy Blueprint rule text. CI enforces both rules with
`scripts/check-licenses.py` and `scripts/check-product-deps.py`.

`ctl/` moved into this repository on 22 October 2026. It is open, so "Everything
else" covers it, and its crates declare `MIT OR Apache-2.0`. `blueprint/` moved in on 23
October 2026. It stays proprietary (owner decision, 24 October 2026). Its rule text,
rules, and data structures are training data for Superfield's fine-tuned model, so
they are never disclosed, published, or released. Open code here may cite Blueprint
rule IDs but must not copy rule text.

Third-party dependencies keep their own licenses.
