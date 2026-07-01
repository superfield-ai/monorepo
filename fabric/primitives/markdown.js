// fabric/primitives/markdown.js — markdown-editor / markdown-preview.
//
// markdown-preview renders Markdown WITHOUT raw HTML injection (C5): everything is
// built from Lit templates and text nodes, never innerHTML of untrusted content.
// Heading elements receive stable ids taken (in document order) from the bound
// Document.headings list, so the outline's view.navigate target can be reflected
// here: the active heading gets aria-current="location" and is scrolled into view —
// the observable, assertable nav effect the flagship grades.
import { html, css } from 'lit';
import { SfElement } from './base.js';
import { tokens } from './tokens.js';

class SfMarkdownEditor extends SfElement {
  static styles = [tokens, css`
    :host { display: flex; flex-direction: column; flex: 1; min-height: 0; }
    textarea {
      width: 100%; min-height: 180px; flex: 1; resize: vertical;
      font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 13px;
      padding: var(--sf-space-md); border: 1px solid var(--sf-border);
      border-radius: var(--sf-radius); background: var(--sf-bg); color: var(--sf-fg);
    }
  `];
  _onInput(ev) {
    const value = ev.target.value;
    // Runtime listens for this to track the working copy keyed by the active doc.
    this.dispatchEvent(new CustomEvent('sf-input', { bubbles: true, composed: true, detail: { value } }));
  }
  render() {
    const id = 'ed';
    const body = typeof this.value === 'string' ? this.value : this.value == null ? '' : String(this.value);
    const label = this.p.label || 'Editor';
    return html`
      <label class="label" for=${id}>${label}</label>
      <textarea id=${id} aria-label=${this.ariaLabelText(label)} .value=${body} @input=${this._onInput}></textarea>`;
  }
}

class SfMarkdownPreview extends SfElement {
  static styles = [tokens, css`
    :host { display: block; flex: 1; min-width: 0; }
    .preview { border: 1px solid var(--sf-border); border-radius: var(--sf-radius); background: var(--sf-bg); padding: var(--sf-space-md); overflow: auto; }
    h1, h2, h3, h4, h5, h6 { line-height: 1.25; margin: var(--sf-space-md) 0 var(--sf-space-xs); scroll-margin-top: var(--sf-space-md); }
    h1 { font-size: 22px; } h2 { font-size: 18px; } h3 { font-size: 16px; }
    [aria-current="location"] { background: #e7f0ff; outline: 2px solid var(--sf-accent); border-radius: var(--sf-radius); padding: 2px 6px; }
    p { margin: var(--sf-space-sm) 0; }
    ul { margin: var(--sf-space-sm) 0; padding-left: var(--sf-space-lg); }
  `];

  _blocks() {
    const src = typeof this.value === 'string' ? this.value : '';
    const headings = Array.isArray(this.headings) ? this.headings : [];
    const lines = src.split('\n');
    const blocks = [];
    let para = [];
    let list = [];
    let headingIdx = 0;
    const flushPara = () => { if (para.length) { blocks.push({ t: 'p', text: para.join(' ') }); para = []; } };
    const flushList = () => { if (list.length) { blocks.push({ t: 'ul', items: list }); list = []; } };
    for (const raw of lines) {
      const line = raw.replace(/\s+$/, '');
      const h = /^(#{1,6})\s+(.*)$/.exec(line);
      const li = /^\s*[-*]\s+(.*)$/.exec(line);
      if (h) {
        flushPara(); flushList();
        const text = h[2];
        const meta = headings[headingIdx];
        const id = meta && meta.id != null ? String(meta.id) : `h-${headingIdx}`;
        headingIdx += 1;
        blocks.push({ t: 'h', level: h[1].length, text, id });
      } else if (li) {
        flushPara();
        list.push(li[1]);
      } else if (line.trim() === '') {
        flushPara(); flushList();
      } else {
        flushList();
        para.push(line.trim());
      }
    }
    flushPara(); flushList();
    return blocks;
  }

  _heading(b) {
    const active = this.activeHeading != null && String(b.id) === String(this.activeHeading);
    const cur = active ? 'location' : 'false';
    const lvl = Math.min(Math.max(b.level, 1), 6);
    const inner = html`<span data-heading-id=${b.id} aria-current=${cur}>${b.text}</span>`;
    switch (lvl) {
      case 1: return html`<h1 id=${b.id}>${inner}</h1>`;
      case 2: return html`<h2 id=${b.id}>${inner}</h2>`;
      case 3: return html`<h3 id=${b.id}>${inner}</h3>`;
      case 4: return html`<h4 id=${b.id}>${inner}</h4>`;
      case 5: return html`<h5 id=${b.id}>${inner}</h5>`;
      default: return html`<h6 id=${b.id}>${inner}</h6>`;
    }
  }

  render() {
    const label = this.p.label || 'Preview';
    const blocks = this._blocks();
    return html`
      ${this.p.label ? html`<p class="label">${label}</p>` : null}
      <article class="preview" aria-label=${this.ariaLabelText(label)}>
        ${blocks.map((b) => {
          if (b.t === 'h') return this._heading(b);
          if (b.t === 'ul') return html`<ul>${b.items.map((i) => html`<li>${i}</li>`)}</ul>`;
          return html`<p>${b.text}</p>`;
        })}
      </article>`;
  }

  updated() {
    if (this.activeHeading == null) return;
    try {
      const el = this.renderRoot.querySelector(`[data-heading-id="${this.activeHeading}"]`);
      if (el && typeof el.scrollIntoView === 'function') el.scrollIntoView({ block: 'start' });
    } catch { /* non-fatal */ }
  }
}

customElements.define('sf-markdown-editor', SfMarkdownEditor);
customElements.define('sf-markdown-preview', SfMarkdownPreview);
