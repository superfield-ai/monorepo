import Alpine from "@alpinejs/csp";

/** A registered store, as Alpine's reactive proxy. Always read stores through this, never a saved reference. */
export function store<T>(name: string): T {
  return Alpine.store(name) as T;
}

/** Registers a store under `name`, replacing any store registered there before. */
export function registerStore(name: string, value: object): void {
  Alpine.store(name, value);
}
