// fabric/primitives/base.js — shared base for every <sf-*> primitive.
//
// The runtime sets three things on a primitive after creating it:
//   el.props    -> the node.props object from the spec (config only, scalars)
//   el.value    -> the REAL data resolved from node.bind (C4); never inline data
//   el.onAction -> (actionName, payload) => runtime.dispatch(...)  (C2)
// plus, for nav-aware primitives, el.headings and el.activeHeading.
//
// `props`/`value` are reactive so a data refresh re-renders. `onAction` is a plain
// (non-reactive) callback. All primitives use Shadow DOM so the design system's
// styles are encapsulated and cannot be overridden by a spec.
import { LitElement } from 'lit';

export class SfElement extends LitElement {
  static properties = {
    props: { attribute: false },
    value: { attribute: false },
    headings: { attribute: false },
    activeHeading: { attribute: false },
    action: { type: String },
  };

  constructor() {
    super();
    this.props = {};
    this.value = undefined;
    this.headings = [];
    this.activeHeading = null;
    this.action = undefined;
    this.onAction = null;
  }

  // Dispatch a named action/intent up to the runtime (C2). Falls back to a DOM
  // event so primitives remain usable without a runtime (tests, storybook).
  dispatch(name, payload) {
    if (typeof this.onAction === 'function') {
      this.onAction(name, payload);
    } else {
      this.dispatchEvent(
        new CustomEvent('sf-action', { bubbles: true, composed: true, detail: { name, payload } })
      );
    }
  }

  get p() {
    return this.props || {};
  }

  ariaLabelText(fallback = '') {
    return this.p.ariaLabel || this.p.label || fallback;
  }
}
