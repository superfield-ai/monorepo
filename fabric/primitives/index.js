// fabric/primitives/index.js — registers all <sf-*> custom elements as a side
// effect. The runtime imports this once before compiling any surface. The set is
// the exact protocol §3.4 / schema.json vocabulary (19 components, C3).
import './layout.js';       // container, stack, grid
import './text.js';         // text, heading, badge
import './collections.js';  // key-value, list, data-table
import './nav.js';          // outline, tree, timeline
import './chart.js';        // chart
import './markdown.js';     // markdown-editor, markdown-preview
import './form.js';         // form, field
import './controls.js';     // action, placeholder
