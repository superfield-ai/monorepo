import Alpine from "@alpinejs/csp";
import { registerComponents } from "./components/registry.ts";
import { ROUTER_STORE, createRouterStore } from "./router/routerStore.ts";
import { ROUTES } from "./router/routes.ts";
import { registerStore, store } from "./state/stores.ts";

registerComponents();

registerStore(ROUTER_STORE, createRouterStore(ROUTES, window));
store<{ start(): void }>(ROUTER_STORE).start();

Alpine.start();

// Leaving the page leaves the screen: tear it down so it stops what it still has in flight.
addEventListener("pagehide", () => {
  const app = document.getElementById("app");
  if (app) Alpine.destroyTree(app);
  store<{ dispose(): void }>(ROUTER_STORE).dispose();
});
