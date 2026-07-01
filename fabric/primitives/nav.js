// fabric/primitives/nav.js — outline / tree / timeline.
//
// `outline` is the flagship generative primitive: a polymorphic navigation list
// over a document's headings (or the document set). Accessibility is a launch
// non-negotiable (PRD §10), so every entry is a REAL <button> (focusable, in tab
// order), the container is role="navigation" with an accessible name, the active
// entry carries aria-current, and rowAction fires on click AND Enter/Space.
import { html, css } from 'lit';
import { SfElement } from './base.js';
import { tokens } from './tokens.js';

function normalizeEntries(value) {
  const arr = Array.isArray(value) ? value : value == null ? [] : [value];
  return arr.map((e, i) => {
    if (e && typeof e === 'object') {
      return {
        id: e.id ?? e.headingId ?? e.key ?? String(i),
        text: e.text ?? e.title ?? e.name ?? e.label ?? JSON.stringify(e),
        level: Number(e.level) || 1,
        raw: e,
      };
    }
    return { id: String(i), text: String(e), level: 1, raw: e };
  });
}

class SfOutline extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    nav { border: 1px solid var(--sf-border); border-radius: var(--sf-radius); background: var(--sf-bg); overflow: hidden; }
    ul { list-style: none; margin: 0; padding: var(--sf-space-xs); }
    li { margin: 0; }
    .entry {
      display: block; width: 100%; text-align: left;
      background: none; border: 0; border-radius: var(--sf-radius);
      padding: 6px var(--sf-space-sm); font: inherit; color: inherit; cursor: pointer;
    }
    .entry:hover { background: var(--sf-bg-subtle); }
    .entry[aria-current="location"] { background: var(--sf-accent); color: var(--sf-accent-fg); font-weight: 600; }
    .empty { color: var(--sf-fg-muted); font-style: italic; padding: var(--sf-space-sm); }
  `];

  _activate(entry, ev) {
    if (ev) ev.preventDefault();
    const action = this.p.rowAction || 'navigate';
    this.dispatch(action, entry.raw);
  }

  _onKey(entry, ev) {
    if (ev.key === 'Enter' || ev.key === ' ' || ev.key === 'Spacebar') {
      this._activate(entry, ev);
    }
  }

  render() {
    const entries = normalizeEntries(this.value);
    const label = this.ariaLabelText(this.p.label || 'Outline');
    return html`
      <nav aria-label=${label}>
        ${this.p.label ? html`<p class="label" style="padding:var(--sf-space-sm) var(--sf-space-sm) 0;">${this.p.label}</p>` : null}
        ${entries.length === 0
          ? html`<p class="empty">No entries.</p>`
          : html`<ul role="list">${entries.map((e) => {
              const active = this.activeHeading != null && String(e.id) === String(this.activeHeading);
              return html`<li role="listitem">
                <button
                  type="button"
                  class="entry"
                  style="padding-left:calc(var(--sf-space-sm) + ${(e.level - 1) * 14}px);"
                  aria-current=${active ? 'location' : 'false'}
                  data-entry-id=${e.id}
                  @click=${(ev) => this._activate(e, ev)}
                  @keydown=${(ev) => this._onKey(e, ev)}
                >${e.text}</button>
              </li>`;
            })}</ul>`}
      </nav>`;
  }
}

class SfTree extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    ul { list-style: none; margin: 0; padding-left: var(--sf-space-md); }
    :host > ul { padding-left: 0; }
    .node { padding: 2px 0; }
    .empty { color: var(--sf-fg-muted); font-style: italic; }
  `];
  _renderNodes(nodes) {
    return html`<ul role="group">${nodes.map((n) => {
      const obj = n && typeof n === 'object' ? n : { text: String(n) };
      const text = obj.text ?? obj.title ?? obj.name ?? String(n);
      const children = Array.isArray(obj.children) ? obj.children : [];
      return html`<li role="treeitem" aria-expanded=${children.length ? 'true' : 'false'}>
        <span class="node">${text}</span>
        ${children.length ? this._renderNodes(children) : null}
      </li>`;
    })}</ul>`;
  }
  render() {
    const nodes = Array.isArray(this.value) ? this.value : [];
    return html`
      ${this.p.label ? html`<p class="label">${this.p.label}</p>` : null}
      <div role="tree" aria-label=${this.ariaLabelText(this.p.label || 'tree')}>
        ${nodes.length ? this._renderNodes(nodes) : html`<p class="empty">No items.</p>`}
      </div>`;
  }
}

class SfTimeline extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    ol { list-style: none; margin: 0; padding: 0; }
    li { padding: var(--sf-space-sm) 0 var(--sf-space-sm) var(--sf-space-md); border-left: 2px solid var(--sf-border); position: relative; }
    li::before { content: ""; position: absolute; left: -5px; top: 14px; width: 8px; height: 8px; border-radius: 50%; background: var(--sf-accent); }
    .when { color: var(--sf-fg-muted); font-size: 12px; }
  `];
  render() {
    const items = Array.isArray(this.value) ? this.value : [];
    return html`
      ${this.p.label ? html`<p class="label">${this.p.label}</p>` : null}
      <ol role="list" aria-label=${this.ariaLabelText(this.p.label || 'timeline')}>
        ${items.map((it) => {
          const obj = it && typeof it === 'object' ? it : { text: String(it) };
          const when = obj.date ?? obj.when ?? obj.time ?? '';
          const text = obj.text ?? obj.title ?? obj.name ?? '';
          return html`<li role="listitem"><div class="when">${when}</div><div>${text}</div></li>`;
        })}
      </ol>`;
  }
}

customElements.define('sf-outline', SfOutline);
customElements.define('sf-tree', SfTree);
customElements.define('sf-timeline', SfTimeline);
