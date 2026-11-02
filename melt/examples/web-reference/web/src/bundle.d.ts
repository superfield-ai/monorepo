// Components import their markup with `with { type: "text" }`.
declare module "*.html" {
  const html: string;
  export default html;
}
declare module "*/chord-client-js/runtime.js" {
  export class Runtime {
    constructor(args: { store: unknown; schema: unknown; mount: HTMLElement });
    start(): void;
  }
}
declare module "*/chord-runtime-js/store.js" {
  export class Store {
    constructor(args: Record<string, unknown>);
    connect(): Promise<boolean>;
  }
}
declare module "*/chord/schema.json" {
  const schema: unknown;
  export default schema;
}
