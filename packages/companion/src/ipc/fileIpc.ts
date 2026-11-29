import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import type {
  CompanionIpcInboxFile,
  CompanionNoticeMessage,
  CompanionStatusMessage,
  CompanionSvcClientPayloadMessage,
  ModIpcOutboxFile,
  ModToCompanionMessage,
} from '@hzn-voice/protocol-common';
import { IPC_VERSION } from '@hzn-voice/protocol-common';

export function resolveDefaultHorizonDirs(): string[] {
  const dirs: string[] = [];
  if (process.env['HORIZON_GAME_DIR']) {
    dirs.push(process.env['HORIZON_GAME_DIR']);
  }
  const home = os.homedir();
  if (process.platform === 'win32') {
    const appData = process.env['APPDATA'] ?? path.join(home, 'AppData', 'Roaming');
    dirs.push(path.join(appData, 'horizon'));
    dirs.push(path.join(appData, '.horizon'));
  } else if (process.platform === 'darwin') {
    dirs.push(path.join(home, 'Library', 'Application Support', 'horizon'));
  } else {
    const xdgData = process.env['XDG_DATA_HOME'] ?? path.join(home, '.local', 'share');
    dirs.push(path.join(xdgData, 'horizon'));
    dirs.push(path.join(home, '.horizon'));
  }
  return [...new Set(dirs)];
}

export function resolveHorizonBaseDir(horizonGameDir?: string): string {
  const candidates = horizonGameDir ? [horizonGameDir] : resolveDefaultHorizonDirs();
  return (
    candidates.find((d) => fs.existsSync(d)) ??
    candidates[0] ??
    path.join(os.homedir(), '.horizon')
  );
}

export function resolveIpcFolder(horizonGameDir?: string): string {
  return path.join(resolveHorizonBaseDir(horizonGameDir), 'horizon-mod-data', 'hzn_voice', 'ipc');
}

export function resolveSettingsOutboxPath(horizonGameDir?: string): string {
  return path.join(
    resolveHorizonBaseDir(horizonGameDir),
    'horizon-mods',
    '.horizon-mod-data',
    'hzn_voice',
    'ipc_outbox',
  );
}

/**
 * Atomic JSON file IPC transport:
 * - Mod -> Companion reads Horizon's zero-fsync `Host::set_setting` slot
 *   (`<game_dir>/horizon-mods/.horizon-mod-data/hzn_voice/ipc_outbox`), falling back to
 *   the legacy `mod_to_companion.json` outbox when present.
 * - Companion -> Mod writes `<game_dir>/horizon-mod-data/hzn_voice/ipc/companion_to_mod.json`
 *   atomically for `Host::data_files().stat()`/`read()`.
 */
export class FileIpcBridge {
  private readonly ipcDir: string;
  private readonly primaryOutboxPath: string;
  private readonly legacyOutboxPath: string;
  private readonly inboxPath: string;
  private activeOutboxPath: string | null = null;
  private dirReady = false;
  private pollTimer: NodeJS.Timeout | null = null;
  private lastSeenSeq = 0;
  private lastOutboxUpdatedAtMs = 0;
  private lastWrittenDigest = '';
  private lastWriteMs = 0;
  private lastWrittenMicDb = -127;
  private pendingOutgoingPayloads: Array<{
    msg: CompanionSvcClientPayloadMessage;
    queuedAtMs: number;
  }> = [];
  private pendingNotices: Array<{ msg: CompanionNoticeMessage; queuedAtMs: number }> = [];
  private nextOutSeq = 1;

  constructor(
    horizonGameDir: string | undefined,
    private readonly onMessages: (messages: ModToCompanionMessage[]) => void,
  ) {
    this.ipcDir = resolveIpcFolder(horizonGameDir);
    this.primaryOutboxPath = resolveSettingsOutboxPath(horizonGameDir);
    this.legacyOutboxPath = path.join(this.ipcDir, 'mod_to_companion.json');
    this.inboxPath = path.join(this.ipcDir, 'companion_to_mod.json');
  }

  getIpcDirectory(): string {
    return this.ipcDir;
  }

  getOutboxPath(): string {
    return this.primaryOutboxPath;
  }

  start(pollIntervalMs = 50): void {
    if (this.pollTimer) {
      return;
    }
    fs.mkdirSync(this.ipcDir, { recursive: true });
    this.dirReady = true;
    this.pollTimer = setInterval(() => this.pollOnce(), pollIntervalMs);
    this.pollTimer.unref();
  }

  stop(): void {
    if (this.pollTimer) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
  }

  pollOnce(): void {
    const candidates: Array<{ path: string; priority: number; mtimeMs: number }> = [];
    for (const [idx, candidatePath] of [this.primaryOutboxPath, this.legacyOutboxPath].entries()) {
      try {
        const st = fs.statSync(candidatePath);
        if (st.isFile()) {
          candidates.push({ path: candidatePath, priority: idx, mtimeMs: st.mtimeMs });
        }
      } catch {
        // Candidate file missing or inaccessible
      }
    }
    if (candidates.length === 0) {
      return;
    }
    candidates.sort((a, b) => (b.mtimeMs !== a.mtimeMs ? b.mtimeMs - a.mtimeMs : a.priority - b.priority));

    for (const candidate of candidates) {
      try {
        const raw = fs.readFileSync(candidate.path, 'utf8');
        const parsed = JSON.parse(raw) as ModIpcOutboxFile;
        if (!parsed || typeof parsed !== 'object' || !Array.isArray(parsed.messages)) {
          continue;
        }
        if (this.activeOutboxPath && this.activeOutboxPath !== candidate.path) {
          this.lastSeenSeq = 0;
          this.lastOutboxUpdatedAtMs = 0;
        }
        this.activeOutboxPath = candidate.path;
        if (parsed.messages.length > 0) {
          let maxSeq = 0;
          for (const m of parsed.messages) {
            if (typeof m.seq === 'number' && m.seq > maxSeq) {
              maxSeq = m.seq;
            }
          }
          if (
            maxSeq > 0 &&
            maxSeq < this.lastSeenSeq &&
            typeof parsed.updatedAtMs === 'number' &&
            parsed.updatedAtMs !== this.lastOutboxUpdatedAtMs
          ) {
            this.lastSeenSeq = 0;
          }
        }
        const fresh = parsed.messages.filter((m) => typeof m.seq === 'number' && m.seq > this.lastSeenSeq);
        if (fresh.length > 0) {
          this.lastSeenSeq = fresh[fresh.length - 1]!.seq;
          if (typeof parsed.updatedAtMs === 'number') {
            this.lastOutboxUpdatedAtMs = parsed.updatedAtMs;
          }
          this.onMessages(fresh);
        }
        return;
      } catch {
        // Ignore transient partial/locked read or non-JSON scalar setting; try next candidate.
      }
    }
  }

  queueOutgoingPayload(channel: string, data: Buffer): void {
    this.pendingOutgoingPayloads.push({
      msg: {
        type: 'svc_client_payload',
        v: IPC_VERSION,
        seq: this.nextOutSeq++,
        channel,
        dataBase64: data.toString('base64'),
      },
      queuedAtMs: Date.now(),
    });
    while (this.pendingOutgoingPayloads.length > 16) {
      this.pendingOutgoingPayloads.shift();
    }
    this.lastWrittenDigest = '';
  }

  queueNotice(level: 'info' | 'warn' | 'error', text: string): void {
    this.pendingNotices.push({
      msg: {
        type: 'notice',
        v: IPC_VERSION,
        seq: this.nextOutSeq++,
        level,
        text,
      },
      queuedAtMs: Date.now(),
    });
    while (this.pendingNotices.length > 8) {
      this.pendingNotices.shift();
    }
    this.lastWrittenDigest = '';
  }

  writeInboxSnapshot(status: CompanionStatusMessage, force = false): boolean {
    if (!this.dirReady) {
      fs.mkdirSync(this.ipcDir, { recursive: true });
      this.dirReady = true;
    }
    const now = Date.now();
    const cutoff = now - 10_000;
    this.pendingOutgoingPayloads = this.pendingOutgoingPayloads.filter(
      (entry) => entry.queuedAtMs >= cutoff,
    );
    this.pendingNotices = this.pendingNotices.filter((entry) => entry.queuedAtMs >= cutoff);

    const roundedMicDb = Math.round(status.micLevelDb);
    const digest = JSON.stringify({
      c: status.connected,
      p: status.protocol,
      v: status.svcCompatVersion ?? null,
      h: status.serverHost ?? null,
      m: status.muted,
      df: status.deafened,
      dis: status.disabled,
      tx: status.transmitting,
      w: status.whispering,
      am: status.activationMode ?? null,
      mg: status.myGroupId ?? null,
      err: status.lastError ?? null,
      tk: status.talkingUuids,
      pl: status.players,
      gr: status.groups,
      ack: this.lastSeenSeq,
      out: this.pendingOutgoingPayloads.map((e) => e.msg.seq),
      nt: this.pendingNotices.map((e) => e.msg.seq),
    });

    const sinceLastWrite = now - this.lastWriteMs;
    const micDeltaLarge =
      Math.abs(roundedMicDb - this.lastWrittenMicDb) >= 3 && sinceLastWrite >= 500;
    if (!force && digest === this.lastWrittenDigest && sinceLastWrite < 2_000 && !micDeltaLarge) {
      return false;
    }

    const inbox: CompanionIpcInboxFile = {
      v: IPC_VERSION,
      updatedAtMs: now,
      lastAckSeq: this.lastSeenSeq,
      status: { ...status, micLevelDb: roundedMicDb, seq: this.nextOutSeq++ },
      outgoingPayloads: this.pendingOutgoingPayloads.map((entry) => entry.msg),
      notices: this.pendingNotices.map((entry) => entry.msg),
    };
    const tmp = `${this.inboxPath}.tmp.${process.pid}`;
    fs.writeFileSync(tmp, JSON.stringify(inbox), 'utf8');
    fs.renameSync(tmp, this.inboxPath);

    this.lastWrittenDigest = digest;
    this.lastWriteMs = now;
    this.lastWrittenMicDb = roundedMicDb;
    return true;
  }
}
