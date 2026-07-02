// studio/netinfo.ts — STUDIO TOOLING (architecture §1.1, protocol §13, C17).
//
// Resolves the reachable network addresses the studio prints on `--public` boot.
// This is developer-tooling concern (only studio/bin/studio.ts uses it), so it lives
// in studio/, never in the pure framework core server/.
//
// the public IP (best-effort) plus LAN addresses, so a human can open the live /
// the public IP (best-effort) plus LAN addresses, so a human can open the live /
// watch / preview URLs from another device on the network (public dev-serving, C14).
//
// All resolution is best-effort and NEVER throws — boot must not fail because the
// network is unreachable. A failed public-IP lookup simply yields null.

import { networkInterfaces } from 'node:os';

/**
 * Non-internal IPv4 addresses from the host's network interfaces (LAN addresses).
 * Excludes loopback / internal interfaces.
 */
export function lanAddresses(): string[] {
  const out: string[] = [];
  const ifaces = networkInterfaces();
  for (const name of Object.keys(ifaces)) {
    for (const info of ifaces[name] || []) {
      if (info && info.family === 'IPv4' && !info.internal) {
        out.push(info.address);
      }
    }
  }
  return out;
}

/**
 * Best-effort public IP via a tiny third-party echo endpoint, with an
 * AbortController timeout. Returns the trimmed body on success, else null.
 * Never throws (network errors / timeouts / non-2xx all resolve to null).
 */
export async function publicIp(
  opts: { timeoutMs?: number } = {},
): Promise<string | null> {
  const timeoutMs = opts.timeoutMs ?? 2000;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const res = await fetch('https://api.ipify.org', {
      signal: controller.signal,
    });
    if (!res.ok) return null;
    const body = (await res.text()).trim();
    return body || null;
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Describe the reachable hosts for the running server: the public IP (if any),
 * the LAN addresses, and a de-duped `hosts` list = [publicIp?, ...lan, '127.0.0.1'].
 */
export async function describeReachable(opts: {
  port: number;
  timeoutMs?: number;
}): Promise<{ publicIp: string | null; lan: string[]; hosts: string[] }> {
  const ip = await publicIp({ timeoutMs: opts.timeoutMs });
  const lan = lanAddresses();
  const ordered = [ip, ...lan, '127.0.0.1'];
  const hosts: string[] = [];
  for (const h of ordered) {
    if (h && !hosts.includes(h)) hosts.push(h);
  }
  return { publicIp: ip, lan, hosts };
}
