/** One screen's place in the UI: the fragment path it answers, its component, and its title. */
export interface Route {
  /** A URLPattern pathname, matched against the fragment: "#/record" is matched as "/record". */
  pattern: string;
  screen: string;
  title: string;
}

/** The route table: the only map from UI locations to screens. The first matching route wins. */
export const ROUTES: readonly Route[] = [
  { pattern: "/", screen: "homeScreen", title: "Home" },
  { pattern: "/record", screen: "recordScreen", title: "Record" },
  { pattern: "/chord", screen: "chordScreen", title: "Chord surface" },
];

/** Shown for a fragment no route matches. */
export const NOT_FOUND: Route = { pattern: "", screen: "notFoundScreen", title: "Page not found" };

/** The shell's navigation: one link per screen. */
export const NAV_LINKS: ReadonlyArray<{ href: string; label: string; screen: string }> = [
  { href: "#/", label: "Home", screen: "homeScreen" },
  { href: "#/record", label: "Record", screen: "recordScreen" },
  { href: "#/chord", label: "Chord", screen: "chordScreen" },
];

export const PRODUCT = "Melt reference app";
