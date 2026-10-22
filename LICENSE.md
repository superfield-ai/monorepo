# Licensing

This repository holds several products under two policies.

| Directory       | License                                                                              |
| --------------- | ------------------------------------------------------------------------------------ |
| `platform/`     | Proprietary. All rights reserved. No license is granted. See `platform/LICENSE`.     |
| Everything else | MIT or Apache-2.0, at the licensee's option. See `LICENSE-MIT` and `LICENSE-APACHE`. |

Open products must never depend on `platform/`. CI enforces both rules with
`scripts/check-licenses.py` and `scripts/check-product-deps.py`.

`ctl/` moved into this repository on 22 October 2026. It is open, so "Everything
else" covers it, and its crates declare `MIT OR Apache-2.0`. `blueprint` lives in its
own repository until `blueprint-import` moves it here. It is proprietary. Open code here
may cite Blueprint rule IDs but must not copy rule text.

Third-party dependencies keep their own licenses.
