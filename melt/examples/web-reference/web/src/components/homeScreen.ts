import { api, describe } from "../api.ts";
import template from "./homeScreen.html" with { type: "text" };
import type { Component } from "./component.ts";

/** The first screen: who is signed in, and a way out. */
export const homeScreen: Component = {
  name: "homeScreen",
  template,
  data: () => {
    const ctl = new AbortController();
    return {
      signedIn: false,
      failed: false,
      message: "",
      user: "",
      role: "",
      async init(this: { signedIn: boolean; failed: boolean; message: string; user: string; role: string }) {
        try {
          const info = await api.session(ctl.signal);
          this.user = info.user;
          this.role = info.role;
          this.signedIn = true;
        } catch (error) {
          if (ctl.signal.aborted) return;
          this.failed = true;
          this.message = describe(error);
        }
      },
      async signOut(this: { failed: boolean; message: string }) {
        try {
          await api.signOut();
        } catch (error) {
          this.failed = true;
          this.message = describe(error);
          return;
        }
        location.reload();
      },
      destroy() {
        ctl.abort();
      },
    };
  },
};
