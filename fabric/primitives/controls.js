// fabric/primitives/controls.js — action (button) / placeholder (safe fallback).
//
// `action` dispatches a NAMED action (C2) — never inline logic. `placeholder` is
// what the runtime renders for an unknown component, an unresolved binding, or a
// node it cannot compile (C3/C9): it shows the node kind + diagnostic and NEVER
// crashes or leaves a blank box.
import { html, css } from 'lit';
import { SfElement } from './base.js';
import { tokens } from './tokens.js';

class SfAction extends SfElement {
  static styles = [tokens, css`
    :host { display: inline-block; }
    button {
      font: inherit; cursor: pointer; padding: var(--sf-space-sm) var(--sf-space-md);
      border-radius: var(--sf-radius); border: 1px solid var(--sf-border);
      background: var(--sf-bg); color: var(--sf-fg);
    }
    button.primary { background: var(--sf-accent); border-color: var(--sf-accent); color: var(--sf-accent-fg); }
    button.danger { background: var(--sf-danger); border-color: var(--sf-danger); color: #fff; }
    :host([full]) button, button.full { width: 100%; }
    button[disabled] { opacity: 0.5; cursor: not-allowed; }
  `];
  _onClick() {
    if (this.action) this.dispatch(this.action, this.value);
  }
  render() {
    const label = this.p.label || this.action || 'Action';
    const variant = this.p.variant === 'primary' ? 'primary' : this.p.variant === 'danger' ? 'danger' : '';
    const cls = [variant, this.p.fullWidth ? 'full' : ''].filter(Boolean).join(' ');
    return html`<button type="button" class=${cls} aria-label=${this.ariaLabelText(label)} @click=${this._onClick}>${label}</button>`;
  }
}

class SfPlaceholder extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    .ph {
      border: 1px dashed var(--sf-border); border-radius: var(--sf-radius);
      padding: var(--sf-space-md); background: var(--sf-bg-subtle); color: var(--sf-fg-muted);
    }
    .kind { font-weight: 600; color: var(--sf-fg); }
    code { font-family: ui-monospace, monospace; }
  `];
  render() {
    const message = this.p.message || 'Unavailable component';
    const kind = this.p.kind || 'placeholder';
    return html`
      <div class="ph" role="note" aria-label=${`placeholder: ${message}`} data-placeholder="true" data-kind=${kind}>
        <div class="kind">Unavailable</div>
        <div><code>${message}</code></div>
      </div>`;
  }
}

customElements.define('sf-action', SfAction);
customElements.define('sf-placeholder', SfPlaceholder);
