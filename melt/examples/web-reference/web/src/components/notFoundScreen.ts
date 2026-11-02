import template from "./notFoundScreen.html" with { type: "text" };
import type { Component } from "./component.ts";

/** Shown for a location no route matches. */
export const notFoundScreen: Component = {
  name: "notFoundScreen",
  template,
  data: () => ({}),
};
