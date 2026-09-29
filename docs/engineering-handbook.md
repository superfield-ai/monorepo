# Engineering handbook

## Bad patterns

- Comparing known domain states or fixed identifiers as strings throughout the code; parse them into an enum at the boundary and match variants.
