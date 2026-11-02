/**
 * A component is a markup template plus the Alpine data that drives it. The registry registers it under
 * `name`; place it in a page with `<div x-data="name" x-component="name">`.
 */
export interface Component {
  name: string;
  template: string;
  data: () => object;
}
