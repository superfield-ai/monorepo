import { api, describe } from "../api.ts";
import template from "./recordScreen.html" with { type: "text" };
import type { Component } from "./component.ts";

interface RecordData {
  loading: boolean;
  loaded: boolean;
  failed: boolean;
  message: string;
  id: string;
  title: string;
  status: string;
}

/** One record from an outside service. The server holds the credential and makes the call. */
export const recordScreen: Component = {
  name: "recordScreen",
  template,
  data: () => {
    const ctl = new AbortController();
    return {
      loading: true,
      loaded: false,
      failed: false,
      message: "",
      id: "",
      title: "",
      status: "",
      async init(this: RecordData) {
        try {
          const record = await api.record(ctl.signal);
          this.id = record.id;
          this.title = record.title;
          this.status = record.status;
          this.loaded = true;
        } catch (error) {
          if (ctl.signal.aborted) return;
          this.failed = true;
          this.message = describe(error);
        } finally {
          this.loading = false;
        }
      },
      destroy() {
        ctl.abort();
      },
    };
  },
};
