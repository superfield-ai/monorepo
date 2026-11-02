import Alpine from "@alpinejs/csp";
import { ROUTER_STORE, type RouterStore } from "../router/routerStore.ts";
import { store } from "../state/stores.ts";
import type { Component } from "./component.ts";
import { chordScreen } from "./chordScreen.ts";
import { homeScreen } from "./homeScreen.ts";
import { notFoundScreen } from "./notFoundScreen.ts";
import { recordScreen } from "./recordScreen.ts";
import { shell } from "./shell.ts";

/** Every component. Add new ones here. */
const components: Component[] = [shell, homeScreen, recordScreen, chordScreen, notFoundScreen];

export const templates: Record<string, string> = Object.fromEntries(components.map((c) => [c.name, c.template]));

let registered = false;

/** Stamps component `name` into `el` and initialises what it stamped. */
function stamp(el: HTMLElement, name: string): void {
  el.innerHTML = templates[name] ?? "";
  // Alpine runs directive handlers after it has walked the tree, so the children stamped here were
  // never visited. Initialise them explicitly.
  for (const child of el.children) Alpine.initTree(child as HTMLElement);
}

/**
 * Defines each component's data, the `x-component` directive that stamps a template into an element, and
 * the `x-screen` directive that keeps an element holding the screen the router names.
 */
export function registerComponents(): typeof Alpine {
  if (registered) return Alpine;
  registered = true;

  Alpine.directive("component", (el, { expression }) => stamp(el, expression));

  Alpine.directive("screen", (el, _directive, { effect }) => {
    let current: string | undefined;
    effect(() => {
      const { screen } = store<RouterStore>(ROUTER_STORE).view;
      if (screen === current) return;
      const navigating = current !== undefined;
      current = screen;

      // Tear the old screen down now so its destroy() runs before the new screen starts.
      for (const child of [...el.children]) Alpine.destroyTree(child as HTMLElement);
      // The screen name comes from the route table, never from the location.
      el.innerHTML = `<div class="screen" x-data="${screen}" x-component="${screen}"></div>`;
      for (const child of el.children) Alpine.initTree(child as HTMLElement);

      // After a navigation, not on first render, take a screen-reader user to where they arrived.
      if (navigating) void Alpine.nextTick(() => el.querySelector<HTMLElement>(".screen-heading")?.focus());
    });
  });

  for (const { name, data } of components) Alpine.data(name, data);

  return Alpine;
}
