// fabric/primitives/form.js — form (schema-driven) / field (single input).
// `form` renders labeled inputs from field descriptors (props.fields, the runtime
// supplies the entity's field defs) over the bound record value; `field` is a
// single accessible input. Every input has an associated <label> (a11y).
import { html, css } from 'lit';
import { SfElement } from './base.js';
import { tokens } from './tokens.js';

function inputType(fieldType) {
  switch (fieldType) {
    case 'number': return 'number';
    case 'date': return 'date';
    default: return 'text';
  }
}

class SfField extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    label { display: block; }
    input, select, textarea { width: 100%; padding: var(--sf-space-sm); border: 1px solid var(--sf-border); border-radius: var(--sf-radius); font: inherit; }
  `];
  _onInput(ev) {
    this.dispatchEvent(new CustomEvent('sf-input', {
      bubbles: true, composed: true,
      detail: { name: this.p.name, value: ev.target.value },
    }));
  }
  render() {
    const name = this.p.name || 'field';
    const label = this.p.label || name;
    const type = this.p.type || 'text';
    const id = `f-${name}`;
    const val = this.value == null ? '' : String(this.value);
    if (type === 'enum' && Array.isArray(this.p.options)) {
      return html`
        <label class="label" for=${id}>${label}</label>
        <select id=${id} aria-label=${label} @change=${this._onInput}>
          ${this.p.options.map((o) => html`<option value=${o} ?selected=${o === val}>${o}</option>`)}
        </select>`;
    }
    if (type === 'markdown') {
      return html`
        <label class="label" for=${id}>${label}</label>
        <textarea id=${id} aria-label=${label} .value=${val} @input=${this._onInput}></textarea>`;
    }
    return html`
      <label class="label" for=${id}>${label}${this.p.required ? html` <span aria-hidden="true">*</span>` : null}</label>
      <input id=${id} type=${inputType(type)} aria-label=${label} aria-required=${this.p.required ? 'true' : 'false'} .value=${val} @input=${this._onInput} />`;
  }
}

class SfForm extends SfElement {
  static styles = [tokens, css`
    :host { display: block; }
    form { display: flex; flex-direction: column; gap: var(--sf-space-md); border: 1px solid var(--sf-border); border-radius: var(--sf-radius); padding: var(--sf-space-md); background: var(--sf-bg); }
    .field { display: flex; flex-direction: column; }
    label { font-size: 12px; font-weight: 600; color: var(--sf-fg-muted); margin-bottom: var(--sf-space-xs); }
    input, select, textarea { width: 100%; padding: var(--sf-space-sm); border: 1px solid var(--sf-border); border-radius: var(--sf-radius); font: inherit; }
  `];
  _fields() {
    if (Array.isArray(this.p.fields)) {
      // props.fields may be names (strings) or descriptors; the runtime injects
      // entity field descriptors as `headings`-style metadata on `.headings`? no —
      // descriptors are passed via props.fields when available.
      return this.p.fields.map((f) => (typeof f === 'string' ? { name: f, type: 'text' } : f));
    }
    const rec = this.value && typeof this.value === 'object' ? this.value : {};
    return Object.keys(rec).map((k) => ({ name: k, type: 'text' }));
  }
  _onInput(name, ev) {
    this.dispatchEvent(new CustomEvent('sf-input', {
      bubbles: true, composed: true, detail: { name, value: ev.target.value },
    }));
  }
  render() {
    const rec = this.value && typeof this.value === 'object' ? this.value : {};
    const fields = this._fields();
    return html`
      <form @submit=${(e) => e.preventDefault()} aria-label=${this.ariaLabelText(this.p.label || 'form')}>
        ${this.p.label ? html`<p class="label">${this.p.label}</p>` : null}
        ${fields.map((f) => {
          const id = `ff-${f.name}`;
          const val = rec[f.name] == null ? '' : String(rec[f.name]);
          return html`<div class="field">
            <label for=${id}>${f.label || f.name}</label>
            <input id=${id} type=${inputType(f.type)} .value=${val} @input=${(e) => this._onInput(f.name, e)} />
          </div>`;
        })}
      </form>`;
  }
}

customElements.define('sf-field', SfField);
customElements.define('sf-form', SfForm);
