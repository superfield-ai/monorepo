import Alpine from "@alpinejs/csp";
import { api, describe } from "../api.ts";
import schema from "../../../../../../studio/chord/schema.json";
import clientPage from "../../../../../../studio/chord-client-js/index.html" with { type: "text" };
import template from "./chordScreen.html" with { type: "text" };
import type { Component } from "./component.ts";

/**
 * The 19 primitive templates of studio/chord-client-js, cut out of its index page. The client clones them
 * by id (`sf-t-<name>`), so they must be in the document before the runtime starts.
 */
function primitiveTemplates(): string {
  const start = clientPage.indexOf('<div id="sf-templates"');
  const end = clientPage.indexOf('<script type="module" src="/chord-client-js/runtime.js">');
  if (start < 0 || end < start) throw new Error("the Chord client page has no primitive templates");
  return clientPage.slice(start, end).trimEnd().replace(/<\/div>$/, "") + "</div>";
}

interface ChordGlobals {
  Alpine?: typeof Alpine;
  __SF_NO_AUTOBOOT__?: boolean;
  __SF_STORE__?: unknown;
  __SF_RUNTIME_INSTANCE__?: unknown;
  __SF_DIAGNOSTICS__?: unknown[];
}

/** The running Chord client. The runtime keeps its store on the window, so it starts once per page. */
interface Running {
  mountEl: HTMLElement;
  _mountedKey: string | null;
  render(): void;
}
let running: Running | undefined;

/** The same error capture the Chord client's own boot installs: runtime errors reach __SF_DIAGNOSTICS__. */
function captureErrors(win: ChordGlobals & Window): void {
  const diagnostics = (win.__SF_DIAGNOSTICS__ ??= []);
  win.addEventListener("error", (e) => {
    diagnostics.push({ kind: "console-error", message: String(e.message || e.error), path: "" });
  });
  win.addEventListener("unhandledrejection", (e) => {
    diagnostics.push({ kind: "console-error", message: String(e.reason), path: "" });
  });
}

/**
 * Starts the Chord client on the surface element. It mirrors `boot()` in studio/chord-client-js/runtime.js,
 * which reads its settings from the query string. This page takes them from the server instead.
 */
async function bootChord(
  mount: HTMLElement,
  // SCOUT(web-reference-server-bound-chord-role) EDIT: replace `role: string` with `ticket: string` to match the new
  // `/api/chord` body.
  config: { ws: string; session: string; actor: string; role: string },
): Promise<Running> {
  const win = window as ChordGlobals & Window;
  // The client's module starts itself unless told not to. Set the flag before the module is loaded.
  win.__SF_NO_AUTOBOOT__ = true;
  const [{ Runtime }, { Store }] = await Promise.all([
    import("../../../../../../studio/chord-client-js/runtime.js"),
    import("../../../../../../studio/chord-runtime-js/store.js"),
  ]);
  captureErrors(win);
  win.Alpine = Alpine;
  Alpine.store("sf", { tick: 0, renderCount: 0, healMode: "valid", ok: true, diagnostics: 0 });

  // SCOUT(web-reference-server-bound-chord-role) EDIT: pass the server-issued join ticket from `/api/chord` to the
  // Chord store instead of `config.role`; the browser must not choose the role it joins with.
  const store = new Store({ session: config.session, actor: config.actor, role: config.role, wsUrl: config.ws });
  win.__SF_STORE__ = store;
  const runtime = new Runtime({ store, schema, mount });
  win.__SF_RUNTIME_INSTANCE__ = runtime;
  runtime.start();
  await store.connect();
  return runtime as unknown as Running;
}

/** One screen drawn by the Chord client from a surface a Chord server sends. */
export const chordScreen: Component = {
  name: "chordScreen",
  template,
  data: () => {
    const ctl = new AbortController();
    return {
      failed: false,
      message: "",
      async init(this: { $el: HTMLElement; failed: boolean; message: string }) {
        try {
          const config = await api.chord(ctl.signal);
          const host = this.$el.querySelector<HTMLElement>("#app-surface");
          const templates = this.$el.querySelector<HTMLElement>("#chord-templates");
          if (!host || !templates) throw new Error("the Chord screen is missing its elements");
          templates.innerHTML = primitiveTemplates();
          if (running) {
            // Back on this screen: the old surface element is gone. Point the runtime at the new one and redraw.
            running.mountEl = host;
            running._mountedKey = null;
            running.render();
            return;
          }
          running = await bootChord(host, config);
        } catch (error) {
          if (ctl.signal.aborted) return;
          this.failed = true;
          this.message = describe(error);
        }
      },
      destroy() {
        ctl.abort();
      },
    };
  },
};
