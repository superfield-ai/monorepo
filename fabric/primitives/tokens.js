// fabric/primitives/tokens.js — shared design tokens (the centralized design
// system, WP §4.3 / PRD §10). Accessibility and visual quality are encoded ONCE
// here and inherited by every primitive, so no generated surface can be off-brand
// or inaccessible.
import { css } from 'lit';

export const tokens = css`
  :host {
    --sf-space-xs: 4px;
    --sf-space-sm: 8px;
    --sf-space-md: 16px;
    --sf-space-lg: 24px;
    --sf-radius: 8px;
    --sf-border: #d6d9e0;
    --sf-fg: #1b1f27;
    --sf-fg-muted: #5b6472;
    --sf-bg: #ffffff;
    --sf-bg-subtle: #f5f6f9;
    --sf-accent: #2f6df6;
    --sf-accent-fg: #ffffff;
    --sf-danger: #c2362f;
    --sf-focus: #1142b8;
    font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
    color: var(--sf-fg);
    font-size: 14px;
    line-height: 1.5;
    box-sizing: border-box;
  }
  *, *::before, *::after { box-sizing: border-box; }

  .label {
    font-size: 12px;
    font-weight: 600;
    color: var(--sf-fg-muted);
    text-transform: uppercase;
    letter-spacing: 0.04em;
    margin: 0 0 var(--sf-space-xs);
  }

  /* Visible, high-contrast focus ring — keyboard operability is non-negotiable. */
  :where(button, a, input, textarea, [tabindex]):focus-visible {
    outline: 3px solid var(--sf-focus);
    outline-offset: 2px;
    border-radius: var(--sf-radius);
  }
`;

// Map a spacing token name to a CSS length (props.gap = sm|md|lg).
export function gap(name) {
  return ({ xs: '4px', sm: '8px', md: '16px', lg: '24px' })[name] || '16px';
}
