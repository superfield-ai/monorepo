// fabric/primitives/collections.js — key-value / list / data-table.
// Polymorphic primitives: they absorb arbitrary data shapes (WP §4.3) so "novel
// information" needs new DATA, not new components. data-table is also the runtime's
// polymorphic fallback (C9).
import { html, css } from 'lit';
import { SfElement } from './base.js';
import { tokens } from './tokens.js';

function asRows(value) {
  if (Array.isArray(value)) return value;
  if (value && typeof value === 'object') return [value];
  if (value == null) return [];
  return [{ value }];
}

function inferColumns(rows, declared) {
  if (Array.isArray(declared) && declared.length) return declared;
  const first = rows.find((r) => r && typeof r === 'object' && !Array.isArray(r));
  if (first) return Object.keys(first);
  return ['value'];
}

function cell(row, col) {
  if (row && typeof row === 'object') {
    const v = row[col];
    return v == null ? '' : typeof v === 'object' ? JSON.stringify(v) : String(v);
  }
  return col === 'value' ? String(row) : '';
}

class SfKeyValue extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    dl { margin: 0; display: grid; grid-template-columns: max-content 1fr; gap: var(--sf-space-xs) var(--sf-space-md); }
    dt { color: var(--sf-fg-muted); font-weight: 600; }
    dd { margin: 0; }
    .empty { color: var(--sf-fg-muted); font-style: italic; }
  `];
  render() {
    const obj = this.value && typeof this.value === 'object' && !Array.isArray(this.value) ? this.value : {};
    const entries = Object.entries(obj);
    return html`
      ${this.p.label ? html`<p class="label">${this.p.label}</p>` : null}
      ${entries.length
        ? html`<dl>${entries.map(([k, v]) => html`<dt>${k}</dt><dd>${v == null ? '' : String(v)}</dd>`)}</dl>`
        : html`<p class="empty">No data.</p>`}`;
  }
}

class SfList extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    ul { list-style: none; margin: 0; padding: 0; border: 1px solid var(--sf-border); border-radius: var(--sf-radius); overflow: hidden; }
    li + li { border-top: 1px solid var(--sf-border); }
    .row { display: block; width: 100%; text-align: left; background: var(--sf-bg); border: 0; padding: var(--sf-space-sm) var(--sf-space-md); font: inherit; color: inherit; cursor: pointer; }
    .row:hover, .row[aria-current="true"] { background: var(--sf-bg-subtle); }
    .static { padding: var(--sf-space-sm) var(--sf-space-md); }
    .empty { color: var(--sf-fg-muted); font-style: italic; padding: var(--sf-space-sm) var(--sf-space-md); }
  `];
  render() {
    const rows = asRows(this.value);
    const cols = inferColumns(rows, this.p.columns);
    const rowAction = this.p.rowAction;
    const label = this.p.label;
    return html`
      ${label ? html`<p class="label" id="lbl">${label}</p>` : null}
      <ul role="list" aria-label=${this.ariaLabelText(label || 'list')}>
        ${rows.length === 0 ? html`<li><span class="empty">No items.</span></li>` : null}
        ${rows.map((row, i) => {
          const text = cols.map((c) => cell(row, c)).filter(Boolean).join(' · ');
          return html`<li role="listitem">${
            rowAction
              ? html`<button type="button" class="row" @click=${() => this.dispatch(rowAction, row)}>${text}</button>`
              : html`<span class="static">${text}</span>`
          }</li>`;
        })}
      </ul>`;
  }
}

class SfDataTable extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    table { width: 100%; border-collapse: collapse; border: 1px solid var(--sf-border); border-radius: var(--sf-radius); overflow: hidden; }
    caption { text-align: left; }
    th, td { text-align: left; padding: var(--sf-space-sm) var(--sf-space-md); border-bottom: 1px solid var(--sf-border); vertical-align: top; }
    thead th { background: var(--sf-bg-subtle); font-size: 12px; text-transform: uppercase; letter-spacing: 0.03em; color: var(--sf-fg-muted); }
    tbody tr:last-child td { border-bottom: 0; }
    .rowbtn { background: none; border: 0; padding: 0; font: inherit; color: var(--sf-accent); cursor: pointer; text-align: left; }
    .empty { color: var(--sf-fg-muted); font-style: italic; }
  `];
  render() {
    const rows = asRows(this.value);
    const cols = inferColumns(rows, this.p.columns);
    const rowAction = this.p.rowAction;
    const label = this.p.label || 'Data';
    return html`
      <table aria-label=${this.ariaLabelText(label)}>
        <caption class="label">${label}</caption>
        <thead><tr>${cols.map((c) => html`<th scope="col">${c}</th>`)}</tr></thead>
        <tbody>
          ${rows.length === 0
            ? html`<tr><td colspan=${cols.length}><span class="empty">No data.</span></td></tr>`
            : rows.map(
                (row) => html`<tr>${cols.map((c, ci) =>
                  ci === 0 && rowAction
                    ? html`<td><button type="button" class="rowbtn" @click=${() => this.dispatch(rowAction, row)}>${cell(row, c)}</button></td>`
                    : html`<td>${cell(row, c)}</td>`
                )}</tr>`
              )}
        </tbody>
      </table>`;
  }
}

customElements.define('sf-key-value', SfKeyValue);
customElements.define('sf-list', SfList);
customElements.define('sf-data-table', SfDataTable);
