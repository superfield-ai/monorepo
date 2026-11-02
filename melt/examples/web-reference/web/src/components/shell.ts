import { NAV_LINKS, PRODUCT } from "../router/routes.ts";
import { ROUTER_STORE, type RouterStore } from "../router/routerStore.ts";
import { store } from "../state/stores.ts";
import template from "./shell.html" with { type: "text" };
import type { Component } from "./component.ts";

/** The UI shell: a header with navigation, and one main landmark that `x-screen` fills with the routed screen. */
export const shell: Component = {
  name: "shell",
  template,
  data: () => ({
    product: PRODUCT,
    get links() {
      const { screen } = store<RouterStore>(ROUTER_STORE).view;
      return NAV_LINKS.map((link) => ({ ...link, current: link.screen === screen ? "page" : null }));
    },
  }),
};
