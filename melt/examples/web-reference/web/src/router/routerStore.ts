import { NOT_FOUND, PRODUCT, type Route } from "./routes.ts";

export interface RouterView {
  /** Component name of the screen to show. */
  screen: string;
  title: string;
}

export interface RouterStore {
  readonly view: RouterView;
  /** Follow fragment changes. Called once, by main.ts, after the store is registered. */
  start(): void;
  dispose(): void;
}

/** Name under which the router store is registered. */
export const ROUTER_STORE = "router";

/**
 * The router: the only code that reads the location. Its view names the screen the fragment selects, so
 * links, reload, back, and forward all work through the browser's own history.
 */
export function createRouterStore(routes: readonly Route[], win: Window): RouterStore {
  const initial = match(routes, win.location.hash);
  win.document.title = documentTitle(initial);

  return {
    view: initial,
    listener: undefined as (() => void) | undefined,

    start(this: { view: RouterView; listener?: () => void }) {
      if (this.listener) return;
      this.listener = () => {
        this.view = match(routes, win.location.hash);
        win.document.title = documentTitle(this.view);
      };
      win.addEventListener("hashchange", this.listener);
    },

    dispose(this: { listener?: () => void }) {
      if (this.listener) win.removeEventListener("hashchange", this.listener);
      this.listener = undefined;
    },
  } as RouterStore;
}

function documentTitle(view: RouterView): string {
  return `${view.title} - ${PRODUCT}`;
}

/** The route a fragment selects. "", "#", and "#/" are the first screen. */
export function match(routes: readonly Route[], hash: string): RouterView {
  const fragment = hash.replace(/^#/, "");
  const path = fragment === "" ? "/" : fragment.startsWith("/") ? fragment : `/${fragment}`;
  for (const route of routes) {
    if (route.pattern === path) return { screen: route.screen, title: route.title };
  }
  return { screen: NOT_FOUND.screen, title: NOT_FOUND.title };
}
