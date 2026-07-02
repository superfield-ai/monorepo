// harness/screencast.ts — live CDP screencast of an actor's page (protocol §6.2/§8.2, C14).
//
// Opens a Chrome DevTools Protocol session on one actor's page and forwards each
// `Page.screencastFrame` (base64 JPEG) to `onFrame`. The studio (§10) wires
// `onFrame` to the server's watch channel so a human watches the AGENT'S browser
// live — `{t:"frame", session, data}` frames are relayed to watch-role clients
// ONLY (protocol §8.2). Watch is observe-only and carries no authority (C14): this
// module never drives the page, it only reads frames off the wire.
//
// Every frame is ACKed (CDP backpressure: without the ack Chromium stops sending),
// and stop() stops the screencast and detaches the CDP session cleanly.

import type { Actor } from './harness';

/** Tuning knobs for the screencast; defaults match a low-overhead live preview. */
interface ScreencastOpts {
  /** JPEG quality 0–100 (default 60). */
  quality?: number;
  /** Emit only every Nth frame to throttle bandwidth (default 1 = every frame). */
  everyNthFrame?: number;
}

/**
 * Start a CDP screencast on `actor`'s page, forwarding each JPEG frame as a
 * `data:image/jpeg;base64,...` URL to `onFrame`.
 *
 * @param actor    the actor whose browser is being watched
 * @param onFrame  called once per emitted frame with a JPEG data URL
 * @param opts     quality / frame-rate knobs
 * @returns        a handle whose `stop()` ends the screencast and detaches the CDP session
 */
export async function startScreencast(
  actor: Actor,
  onFrame: (dataUrl: string) => void,
  opts?: ScreencastOpts,
): Promise<{ stop(): Promise<void> }> {
  const client = await actor.page.context().newCDPSession(actor.page);
  await client.send('Page.startScreencast', {
    format: 'jpeg',
    quality: opts?.quality ?? 60,
    everyNthFrame: opts?.everyNthFrame ?? 1,
  });
  client.on('Page.screencastFrame', async ({ data, sessionId }) => {
    try {
      onFrame('data:image/jpeg;base64,' + data);
    } finally {
      // ACK so Chromium keeps streaming (CDP backpressure); ignore detach races.
      await client.send('Page.screencastFrameAck', { sessionId }).catch(() => {});
    }
  });
  return {
    async stop(): Promise<void> {
      await client.send('Page.stopScreencast').catch(() => {});
      await client.detach().catch(() => {});
    },
  };
}
