// fabric/primitives/text.js — text / heading / badge (display primitives).
import { html, css } from 'lit';
import { SfElement } from './base.js';
import { tokens } from './tokens.js';

class SfText extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    p { margin: 0; }
    .muted { color: var(--sf-fg-muted); }
  `];
  render() {
    const content = this.p.text ?? (this.value != null ? String(this.value) : '');
    return html`<p class=${this.p.muted ? 'muted' : ''}>${content}</p>`;
  }
}

class SfHeading extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    h1, h2, h3, h4, h5, h6 { margin: 0 0 var(--sf-space-xs); line-height: 1.25; }
    h1 { font-size: 22px; }
    h2 { font-size: 18px; }
    h3 { font-size: 16px; }
  `];
  render() {
    const level = Math.min(Math.max(Number(this.p.level) || 2, 1), 6);
    const text = this.p.text ?? (this.value != null ? String(this.value) : '');
    // aria-level keeps the heading semantics correct regardless of tag chosen.
    return html`<div role="heading" aria-level=${level}>${this._tag(level, text)}</div>`;
  }
  _tag(level, text) {
    switch (level) {
      case 1: return html`<h1>${text}</h1>`;
      case 2: return html`<h2>${text}</h2>`;
      case 3: return html`<h3>${text}</h3>`;
      case 4: return html`<h4>${text}</h4>`;
      case 5: return html`<h5>${text}</h5>`;
      default: return html`<h6>${text}</h6>`;
    }
  }
}

class SfBadge extends SfElement {
  static styles = [tokens, css`
    :host { display: inline-block; }
    .badge {
      display: inline-block;
      padding: 2px var(--sf-space-sm);
      border-radius: 999px;
      background: var(--sf-bg-subtle);
      border: 1px solid var(--sf-border);
      font-size: 12px;
      font-weight: 600;
      color: var(--sf-fg-muted);
    }
  `];
  render() {
    const text = this.p.text ?? (this.value != null ? String(this.value) : '');
    return html`<span class="badge" role="status">${text}</span>`;
  }
}

customElements.define('sf-text', SfText);
customElements.define('sf-heading', SfHeading);
customElements.define('sf-badge', SfBadge);
