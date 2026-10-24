# Theming

The renderer is GPU-only; theming is applied by the Rust core and emitted as batched quads and text runs.

## Theme Tokens
`Theme` defines:
- `font_scale` for text resizing.
- `high_contrast` for accessibility.
- Color tokens: background, surface, text, muted text, primary, error, success.

## Named tokens (kits)
wham ships a mechanism and a neutral default, never a brand. A host or a kit supplies its own tokens:

```rust
let table = TokenTable {
    light: TokenSet::new()
        .color_hex("background", "#fafafa")?
        .length("gap", 12.0)
        .radius("card", 6.0)
        .text_style("body", TextToken::new(TextStyle::default().family("Kit Sans").weight(450), 17.0)),
    dark: /* the dark variant */ TokenSet::new(),
};
let theme = Theme::from_table(&table, /* dark */ false);
```

- A `TokenSet` holds colours, lengths, radii and text styles by name. Names are free strings.
- A text-style token names a family, a weight and a size. The family and weight come from the font registry (`wham-font`), the size is in logical pixels.
- `Theme::from_table` lays the chosen variant over the neutral default. Tokens named `background`, `surface`, `text`, `text_muted`, `primary`, `error`, `success` and `focus_ring` set the colours widgets read. Tokens named `body`, `label` and `heading` set the text style of each `TextRole`.
- `Theme::color_token`, `length_token`, `radius_token` and `text_token` read any token back. Interpolation blends colours, lengths and radii, and switches text styles at the midpoint.
- `contrast_ratio(a, b)` gives the WCAG ratio so a kit can test its own palette (4.5 for body text).
- Size: a widget draws at the size of its role's token times `font_scale` and the display scale. The neutral role sizes are 15 (body, label) and 16 (heading). A widget whose fixed size differs (12 to 16) keeps its ratio to the role size, so the neutral default draws at today's sizes. Rows, hit areas and measured text widths follow the token: a token above the neutral size makes taller rows, a smaller one keeps the neutral row height.

## High-Contrast
Set `Theme.high_contrast = true` and increase contrast ratios in `ThemeColors`. Use larger `font_scale` for readability.

## Mobile
Increase `font_scale` to 1.2–1.4 and reduce line spacing where needed.

