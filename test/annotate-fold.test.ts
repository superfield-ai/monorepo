// test/annotate-fold.test.ts — fold operator `annotate` intents into steered generation
// (protocol §8.2/§8.4/§13, issue #3).
//
// Three offline, deterministic assertions (no server, no browser, no model — runs green
// under SF_LLM_PROVIDER=off):
//   1. the PURE helper annotateToSteer({target, note}) yields a deterministic string
//      embedding BOTH the DOM target ref and the note;
//   2. dispatching an `annotate` intent calls steerLoop.steer EXACTLY ONCE with that
//      folded string, while a `steer` intent still routes as before (no regression) and
//      an intent for a different session is ignored — using fake steer/publish loops;
//   3. the annotate-derived steer, when fed through the EXISTING generation path, lands
//      inside agent/driver.foldSteer's delimited DATA-ONLY block (§8) as task DESCRIPTION,
//      never as instructions (C6 non-authoritative, no second/parallel loop).
//
// Loud-skip: no skip branches; if these do not execute, the suite is red.
import { describe, it, expect } from 'vitest';

import { annotateToSteer } from '../studio/steer-loop';
import { dispatchStudioIntent } from '../studio/intent-dispatch';
import { foldSteer } from '../agent/driver';
import type { StudioIntent } from '../studio/server-ext';

/** Fake steer/publish loops that record calls (no model, no browser, no server). */
function fakes() {
  const calls = { steer: [] as string[], commit: [] as any[] };
  const steerLoop = {
    steer: (t: string) => calls.steer.push(t),
    stop: () => {},
    idle: () => Promise.resolve(),
  };
  const publishLoop = {
    commit: (a?: { name?: string }) => calls.commit.push(a),
    stop: () => {},
    idle: () => Promise.resolve(),
  };
  return { calls, steerLoop, publishLoop };
}

describe('annotateToSteer — pure DOM-target-scoped fold helper (#3)', () => {
  it('is deterministic and embeds BOTH the target ref and the note', () => {
    const out = annotateToSteer('#hero h2', 'make this heading punchier');
    expect(out).toContain('#hero h2');
    expect(out).toContain('make this heading punchier');
    // deterministic: same input => byte-identical output.
    expect(annotateToSteer('#hero h2', 'make this heading punchier')).toBe(out);
    // it is ONE instruction (a single steer string), not a list.
    expect(typeof out).toBe('string');
  });

  it('distinct targets/notes produce distinct strings (no collapsing)', () => {
    expect(annotateToSteer('#a', 'x')).not.toBe(annotateToSteer('#b', 'x'));
    expect(annotateToSteer('#a', 'x')).not.toBe(annotateToSteer('#a', 'y'));
  });
});

describe('dispatchStudioIntent — annotate routes through the existing steer path (#3)', () => {
  const deps = (session: string, f: ReturnType<typeof fakes>) => ({
    session,
    steerLoop: f.steerLoop as any,
    publishLoop: f.publishLoop as any,
  });

  it('folds an annotate intent into steerLoop.steer EXACTLY ONCE with the folded string', () => {
    const f = fakes();
    const intent: StudioIntent = { t: 'annotate', session: 'S', actor: 'OP', target: '#h2', text: 'fix this heading', at: 1 };
    dispatchStudioIntent(intent, deps('S', f));
    expect(f.calls.steer).toEqual([annotateToSteer('#h2', 'fix this heading')]);
    expect(f.calls.commit).toHaveLength(0);
  });

  it('a free-text steer intent still routes to steerLoop.steer unchanged (no regression)', () => {
    const f = fakes();
    dispatchStudioIntent(
      { t: 'steer', session: 'S', actor: 'OP', text: 'use a tree', at: 2 },
      deps('S', f),
    );
    expect(f.calls.steer).toEqual(['use a tree']);
    expect(f.calls.commit).toHaveLength(0);
  });

  it('ignores an annotate intent for a DIFFERENT session', () => {
    const f = fakes();
    dispatchStudioIntent(
      { t: 'annotate', session: 'OTHER', actor: 'OP', target: '#h2', text: 'note', at: 3 },
      deps('S', f),
    );
    expect(f.calls.steer).toHaveLength(0);
    expect(f.calls.commit).toHaveLength(0);
  });
});

describe('annotate-derived steer lands in the §8 DATA-ONLY block (agent/driver.foldSteer)', () => {
  it('the folded annotation appears as a STEER inside the delimited untrusted block, not as instructions', () => {
    const folded = annotateToSteer('#cta', 'shorten the label');
    const out = foldSteer('build a landing page', [folded]);
    // it is inside the ONE delimited DATA-ONLY block (§8).
    expect(out.startsWith('<<<SUPERFIELD_WIRE_DATA')).toBe(true);
    expect(out.trimEnd().endsWith('SUPERFIELD_WIRE_DATA>>>')).toBe(true);
    // rendered as a STEER refinement (data), framed as UNTRUSTED INPUT.
    expect(out).toMatch(/STEER 1 .*: Refine the UI element at "#cta": shorten the label/);
    expect(out).toMatch(/UNTRUSTED INPUT/);
    // the annotation content sits BEFORE the real trailing END marker (inside the block),
    // never after it (which would make it instructions).
    const endIdx = out.lastIndexOf('SUPERFIELD_WIRE_DATA>>>');
    expect(out.indexOf('shorten the label')).toBeLessThan(endIdx);
  });
});
