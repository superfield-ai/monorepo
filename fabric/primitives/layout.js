// fabric/primitives/layout.js — container / stack / grid.
// Layout primitives expose a <slot>; the runtime appends the compiled child
// elements as light-DOM children which slot in. Composition lives in the DOM
// tree, arrangement is driven by props (direction/gap/align/density) — the design
// system enforces spacing/hierarchy (WP §5.2 "constrain composition").
import { html, css } from 'lit';
import { SfElement } from './base.js';
import { tokens, gap } from './tokens.js';

class SfContainer extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    .box {
      background: var(--sf-bg);
      border: 1px solid var(--sf-border);
      border-radius: var(--sf-radius);
      padding: var(--sf-space-md);
    }
    :host([flush]) .box { border: 0; padding: 0; background: transparent; }
  `];
  render() {
    return html`
      <section class="box" role="group" aria-label=${this.ariaLabelText('section')}>
        ${this.p.label ? html`<p class="label">${this.p.label}</p>` : null}
        <slot></slot>
      </section>`;
  }
}

class SfStack extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    .stack { display: flex; }
  `];
  render() {
    const dir = this.p.direction === 'row' ? 'row' : 'column';
    const g = gap(this.p.gap || (this.p.density === 'compact' ? 'sm' : 'md'));
    const align = this.p.align || 'stretch';
    const grow = this.p.grow ? '1' : '0';
    return html`
      <div
        class="stack"
        style="flex-direction:${dir};gap:${g};align-items:${align};flex:${grow};"
      ><slot></slot></div>`;
  }
}

class SfGrid extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    .grid { display: grid; }
  `];
  render() {
    const cols = Number(this.p.columns) > 0 ? Number(this.p.columns) : 2;
    const g = gap(this.p.gap || 'md');
    return html`
      <div class="grid" style="grid-template-columns:repeat(${cols},1fr);gap:${g};">
        <slot></slot>
      </div>`;
  }
}

customElements.define('sf-container', SfContainer);
customElements.define('sf-stack', SfStack);
customElements.define('sf-grid', SfGrid);
