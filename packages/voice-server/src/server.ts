import crypto from 'node:crypto';
import dgram from 'node:dgram';
import http from 'node:http';
import {
  distance3D,
  type GroupType,
  type Vec3,
  type VoiceGroupView,
  type VoicePlayerView,
} from '@hzn-voice/protocol-common';
import {
  computeHmacAuthProof,
  decodeHznInner,
  deriveHznSessionKey,
  encodeHznInner,
  generateX25519KeyPair,
  HznDirection,
  HznPacketId,
  openHznPacket,
  parseOuterHeader,
  ReplayWindow,
  sealHznPacket,
  type HznHandshakeRequest,
  type HznHandshakeResponse,
} from '@hzn-voice/companion/hzn-protocol';

interface PeerSession {
  sessionId: number;
  playerUuid: string;
  playerName: string;
  sessionKey: Buffer;
  txCounter: bigint;
  rxReplay: ReplayWindow;
  endpoint?: { address: string; port: number };
  pos: Vec3;
  dimension: string;
  muted: boolean;
  disabled: boolean;
  groupId?: string;
  lastSeenMs: number;
}

interface ServerGroup extends VoiceGroupView {
  password?: string;
}

export interface HznVoiceServerOptions {
  host?: string;
  httpPort?: number;
  udpPort?: number;
  sharedSecret?: string;
  maxVoiceDistance?: number;
  whisperDistance?: number;
  keepAliveMs?: number;
}

export class HznVoiceServer {
  private httpServer: http.Server | null = null;
  private udpSocket: dgram.Socket | null = null;
  private pruneTimer: NodeJS.Timeout | null = null;
  private readonly sessions = new Map<number, PeerSession>();
  private readonly groups = new Map<string, ServerGroup>();

  private boundHttpPort = 0;
  private boundUdpPort = 0;

  constructor(private readonly options: HznVoiceServerOptions = {}) {}

  async start(): Promise<{ host: string; httpPort: number; udpPort: number }> {
    const host = this.options.host ?? '127.0.0.1';
    const maxVoiceDistance = this.options.maxVoiceDistance ?? 48;
    const whisperDistance = this.options.whisperDistance ?? 16;
    const keepAliveMs = this.options.keepAliveMs ?? 1000;

    this.udpSocket = dgram.createSocket('udp4');
    this.udpSocket.on('message', (raw, rinfo) => this.handleUdp(raw, rinfo));
    await new Promise<void>((resolve) =>
      this.udpSocket!.bind(this.options.udpPort ?? 0, host, resolve),
    );
    this.boundUdpPort = this.udpSocket.address().port;

    this.httpServer = http.createServer((req, res) => {
      if (req.method !== 'POST' || req.url !== '/v1/handshake') {
        res.statusCode = 404;
        res.end('Not found');
        return;
      }
      const chunks: Buffer[] = [];
      req.on('data', (c: Buffer) => chunks.push(c));
      req.on('end', () => {
        try {
          const body = JSON.parse(Buffer.concat(chunks).toString('utf8')) as HznHandshakeRequest;
          if (body.protocolVersion !== 1 || !body.playerUuid || !body.clientPublicKeyB64) {
            res.statusCode = 400;
            res.end('Invalid handshake payload');
            return;
          }
          if (this.options.sharedSecret) {
            const expected = computeHmacAuthProof(
              this.options.sharedSecret,
              body.playerUuid,
              body.playerName,
              body.timestampMs,
            );
            const a = Buffer.from(expected, 'utf8');
            const b = Buffer.from(body.authToken ?? '', 'utf8');
            if (a.length !== b.length || !crypto.timingSafeEqual(a, b)) {
              res.statusCode = 401;
              res.end('Invalid auth token');
              return;
            }
          }

          const { publicKeyDerB64, privateKey } = generateX25519KeyPair();
          const salt = crypto.randomBytes(16);
          const sessionKey = deriveHznSessionKey(privateKey, body.clientPublicKeyB64, salt);
          const sessionId = crypto.randomBytes(4).readUInt32BE(0) || 1;

          this.sessions.set(sessionId, {
            sessionId,
            playerUuid: body.playerUuid,
            playerName: body.playerName || body.playerUuid,
            sessionKey,
            txCounter: 0n,
            rxReplay: new ReplayWindow(),
            pos: { x: 0, y: 64, z: 0 },
            dimension: 'minecraft:overworld',
            muted: false,
            disabled: false,
            lastSeenMs: Date.now(),
          });

          const response: HznHandshakeResponse = {
            protocolVersion: 1,
            sessionId,
            udpPort: this.boundUdpPort,
            serverPublicKeyB64: publicKeyDerB64,
            saltB64: salt.toString('base64'),
            maxVoiceDistance,
            whisperDistance,
            keepAliveMs,
            codec: 'opus',
          };
          res.statusCode = 200;
          res.setHeader('content-type', 'application/json');
          res.end(JSON.stringify(response));
        } catch (err) {
          res.statusCode = 400;
          res.end(err instanceof Error ? err.message : 'Bad request');
        }
      });
    });

    await new Promise<void>((resolve) =>
      this.httpServer!.listen(this.options.httpPort ?? 0, host, resolve),
    );
    this.boundHttpPort = (this.httpServer.address() as { port: number }).port;

    this.pruneTimer = setInterval(() => {
      const now = Date.now();
      let changed = false;
      for (const [id, peer] of this.sessions.entries()) {
        if (now - peer.lastSeenMs > keepAliveMs * 15) {
          this.sessions.delete(id);
          changed = true;
        }
      }
      if (changed) {
        this.broadcastStates();
      }
    }, keepAliveMs * 2);
    this.pruneTimer.unref();

    return { host, httpPort: this.boundHttpPort, udpPort: this.boundUdpPort };
  }

  async stop(): Promise<void> {
    if (this.pruneTimer) {
      clearInterval(this.pruneTimer);
      this.pruneTimer = null;
    }
    this.sessions.clear();
    this.groups.clear();
    if (this.udpSocket) {
      await new Promise<void>((resolve) => this.udpSocket!.close(() => resolve()));
      this.udpSocket = null;
    }
    if (this.httpServer) {
      await new Promise<void>((resolve) => this.httpServer!.close(() => resolve()));
      this.httpServer = null;
    }
  }

  private handleUdp(raw: Buffer, rinfo: dgram.RemoteInfo): void {
    const hdr = parseOuterHeader(raw);
    if (!hdr) return;
    const peer = this.sessions.get(hdr.sessionId);
    if (!peer) return;

    try {
      const opened = openHznPacket(peer.sessionKey, HznDirection.ClientToServer, raw);
      if (!peer.rxReplay.accept(opened.counter)) {
        return;
      }
      peer.endpoint = { address: rinfo.address, port: rinfo.port };
      peer.lastSeenMs = Date.now();
      const msg = decodeHznInner(opened.plaintext);

      switch (msg.id) {
        case HznPacketId.AuthPing:
          this.sendToPeer(peer, {
            id: HznPacketId.AuthPong,
            clientTimeMs: msg.clientTimeMs,
            serverTimeMs: BigInt(Date.now()),
          });
          this.broadcastStates();
          this.sendGroupEvent(peer);
          break;
        case HznPacketId.KeepAlive:
          this.sendToPeer(peer, { id: HznPacketId.KeepAlive });
          break;
        case HznPacketId.PositionUpdate:
          peer.pos = msg.pos;
          peer.dimension = msg.dimension;
          break;
        case HznPacketId.StateSync:
          peer.muted = msg.muted;
          peer.disabled = msg.disabled;
          this.broadcastStates();
          break;
        case HznPacketId.GroupCmd:
          this.handleGroupCmd(peer, msg.op, msg.jsonPayload);
          break;
        case HznPacketId.VoiceTx:
          this.routeVoice(peer, msg.seq, msg.whispering, msg.opusData);
          break;
        default:
          break;
      }
    } catch {
      // Ignore tampered or unauthenticated packets
    }
  }

  private routeVoice(sender: PeerSession, seq: number, whispering: boolean, opusData: Buffer): void {
    if (sender.muted || sender.disabled) {
      return;
    }
    const maxDist = whispering
      ? (this.options.whisperDistance ?? 16)
      : (this.options.maxVoiceDistance ?? 48);
    const senderGroup = sender.groupId ? this.groups.get(sender.groupId) : undefined;

    for (const target of this.sessions.values()) {
      if (target.sessionId === sender.sessionId || target.disabled || !target.endpoint) {
        continue;
      }

      const sameGroup = Boolean(sender.groupId && target.groupId === sender.groupId);
      if (sameGroup) {
        this.sendToPeer(target, {
          id: HznPacketId.VoiceRx,
          senderUuid: sender.playerUuid,
          seq,
          kind: 1, // group
          whispering,
          maxDistance: maxDist,
          opusData,
        });
        continue;
      }

      // Enforce group isolation rules
      const targetGroup = target.groupId ? this.groups.get(target.groupId) : undefined;
      if (senderGroup && senderGroup.groupType !== 'open') {
        continue;
      }
      if (targetGroup && targetGroup.groupType === 'isolated') {
        continue;
      }
      if (target.dimension !== sender.dimension) {
        continue;
      }

      if (distance3D(sender.pos, target.pos) <= maxDist) {
        this.sendToPeer(target, {
          id: HznPacketId.VoiceRx,
          senderUuid: sender.playerUuid,
          seq,
          kind: 0, // proximity
          whispering,
          maxDistance: maxDist,
          opusData,
        });
      }
    }
  }

  private handleGroupCmd(peer: PeerSession, op: number, jsonPayload: string): void {
    const data = JSON.parse(jsonPayload) as {
      name?: string;
      groupId?: string;
      password?: string;
      groupType?: GroupType;
    };

    if (op === 0 && data.name) {
      const id = crypto.randomUUID();
      const group: ServerGroup = {
        id,
        name: data.name.slice(0, 24),
        hasPassword: Boolean(data.password),
        groupType: data.groupType ?? 'normal',
        password: data.password,
      };
      this.groups.set(id, group);
      peer.groupId = id;
    } else if (op === 1 && data.groupId) {
      const g = this.groups.get(data.groupId);
      if (!g) {
        this.sendGroupEvent(peer, 'Group not found');
        return;
      }
      if (g.hasPassword && g.password !== data.password) {
        this.sendGroupEvent(peer, 'Wrong group password');
        return;
      }
      peer.groupId = g.id;
    } else if (op === 2) {
      const oldId = peer.groupId;
      peer.groupId = undefined;
      if (oldId) {
        const stillOccupied = [...this.sessions.values()].some((p) => p.groupId === oldId);
        if (!stillOccupied) {
          this.groups.delete(oldId);
        }
      }
    }

    this.broadcastStates();
    for (const p of this.sessions.values()) {
      this.sendGroupEvent(p);
    }
  }

  private sendGroupEvent(peer: PeerSession, error?: string): void {
    const publicGroups: VoiceGroupView[] = [...this.groups.values()].map((g) => ({
      id: g.id,
      name: g.name,
      hasPassword: g.hasPassword,
      groupType: g.groupType,
    }));
    this.sendToPeer(peer, {
      id: HznPacketId.GroupEvent,
      jsonPayload: JSON.stringify({
        groups: publicGroups,
        myGroupId: peer.groupId,
        error,
      }),
    });
  }

  private broadcastStates(): void {
    const views: VoicePlayerView[] = [...this.sessions.values()].map((p) => ({
      uuid: p.playerUuid,
      name: p.playerName,
      muted: p.muted,
      disabled: p.disabled,
      disconnected: !p.endpoint,
      groupId: p.groupId,
    }));
    const jsonPeers = JSON.stringify(views);
    for (const p of this.sessions.values()) {
      if (p.endpoint) {
        this.sendToPeer(p, {
          id: HznPacketId.StateSync,
          muted: p.muted,
          disabled: p.disabled,
          jsonPeers,
        });
      }
    }
  }

  private sendToPeer(peer: PeerSession, msg: Parameters<typeof encodeHznInner>[0]): void {
    if (!this.udpSocket || !peer.endpoint) {
      return;
    }
    const sealed = sealHznPacket(
      peer.sessionKey,
      peer.sessionId,
      HznDirection.ServerToClient,
      peer.txCounter++,
      encodeHznInner(msg),
    );
    this.udpSocket.send(sealed, peer.endpoint.port, peer.endpoint.address);
  }
}
