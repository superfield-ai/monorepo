// fabric/primitives/chart.js — chart (infers axes, polymorphic).
// Renders a simple, accessible bar representation: the figure has role="img" with
// a text summary, and a visually-hidden data table provides the values to AT
// (accessibility is non-negotiable, PRD §10). No external charting dependency.
import { html, css } from 'lit';
import { SfElement } from './base.js';
import { tokens } from './tokens.js';

function inferSeries(value, props) {
  const rows = Array.isArray(value) ? value : value && typeof value === 'object' ? [value] : [];
  if (!rows.length) return { points: [], xKey: props.x || 'label', yKey: props.y || 'value' };
  const first = rows.find((r) => r && typeof r === 'object') || {};
  const keys = Object.keys(first);
  const yKey = props.y || keys.find((k) => typeof first[k] === 'number') || keys[1] || 'value';
  const xKey = props.x || keys.find((k) => k !== yKey) || 'label';
  const points = rows.map((r, i) => ({
    label: r && typeof r === 'object' ? String(r[xKey] ?? i) : String(i),
    value: Number((r && typeof r === 'object' ? r[yKey] : r)) || 0,
  }));
  return { points, xKey, yKey };
}

class SfChart extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    figure { margin: 0; border: 1px solid var(--sf-border); border-radius: var(--sf-radius); padding: var(--sf-space-md); background: var(--sf-bg); }
    .bars { display: flex; align-items: flex-end; gap: var(--sf-space-sm); height: 120px; }
    .bar { background: var(--sf-accent); border-radius: 4px 4px 0 0; min-width: 18px; flex: 1; }
    .x { display: flex; gap: var(--sf-space-sm); margin-top: var(--sf-space-xs); }
    .x span { flex: 1; text-align: center; font-size: 11px; color: var(--sf-fg-muted); }
    .sr-only { position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0 0 0 0); }
  `];
  render() {
    const { points, xKey, yKey } = inferSeries(this.value, this.p);
    const max = points.reduce((m, p) => Math.max(m, p.value), 0) || 1;
    const label = this.p.label || 'Chart';
    const summary = `${label}: ${points.length} points, ${xKey} vs ${yKey}`;
    return html`
      <figure role="img" aria-label=${summary}>
        ${this.p.label ? html`<figcaption class="label">${label}</figcaption>` : null}
        <div class="bars">
          ${points.map((p) => html`<div class="bar" style="height:${Math.round((p.value / max) * 100)}%" title=${`${p.label}: ${p.value}`}></div>`)}
        </div>
        <div class="x">${points.map((p) => html`<span>${p.label}</span>`)}</div>
        <table class="sr-only">
          <caption>${summary}</caption>
          <thead><tr><th>${xKey}</th><th>${yKey}</th></tr></thead>
          <tbody>${points.map((p) => html`<tr><td>${p.label}</td><td>${p.value}</td></tr>`)}</tbody>
        </table>
      </figure>`;
  }
}

customElements.define('sf-chart', SfChart);
