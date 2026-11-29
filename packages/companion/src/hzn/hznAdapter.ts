import dgram from 'node:dgram';
import {
  VoiceAdapter,
  type GroupType,
  type Vec3,
  type VoiceAdapterStateSnapshot,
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
  ReplayWindow,
  sealHznPacket,
  type HznHandshakeRequest,
  type HznHandshakeResponse,
} from './protocol.js';

export interface HznAdapterOptions {
  serverUrl: string;
  playerUuid: string;
  playerName: string;
  sharedSecret?: string;
  bearerToken?: string;
}

export class HznAdapter extends VoiceAdapter {
  readonly protocol = 'hzn' as const;

  private socket: dgram.Socket | null = null;
  private authTimer: NodeJS.Timeout | null = null;
  private keepAliveTimer: NodeJS.Timeout | null = null;

  private sessionId = 0;
  private sessionKey: Buffer | null = null;
  private udpTarget: { host: string; port: number } | null = null;
  private txCounter = 0n;
  private readonly rxReplay = new ReplayWindow();

  private connected = false;
  private maxVoiceDistance = 48;
  private keepAliveMs = 1000;
  private lastRxMs = 0;
  private audioSeq = 0;
  private stopSent = true;
  private muted = false;
  private disabled = false;

  private players: VoicePlayerView[] = [];
  private groups: VoiceGroupView[] = [];
  private myGroupId: string | undefined;
  private lastError: string | undefined;

  constructor(private readonly options: HznAdapterOptions) {
    super();
  }

  isConnected(): boolean {
    return this.connected;
  }

  getSnapshot(): VoiceAdapterStateSnapshot {
    return {
      connected: this.connected,
      protocol: 'hzn',
      compatVersion: 1,
      serverHost: this.udpTarget
        ? `${this.udpTarget.host}:${this.udpTarget.port}`
        : this.options.serverUrl,
      selfUuid: this.options.playerUuid,
      groupsEnabled: true,
      voiceDistance: this.maxVoiceDistance,
      players: this.players,
      groups: this.groups,
      myGroupId: this.myGroupId,
      lastError: this.lastError,
    };
  }

  async connect(): Promise<void> {
    this.disconnect();
    const { publicKeyDerB64, privateKey } = generateX25519KeyPair();
    const timestampMs = Date.now();
    const authToken = this.options.sharedSecret
      ? computeHmacAuthProof(
          this.options.sharedSecret,
          this.options.playerUuid,
          this.options.playerName,
          timestampMs,
        )
      : (this.options.bearerToken ?? '');

    const reqBody: HznHandshakeRequest = {
      protocolVersion: 1,
      playerUuid: this.options.playerUuid,
      playerName: this.options.playerName,
      clientPublicKeyB64: publicKeyDerB64,
      timestampMs,
      authToken,
    };

    const baseUrl = this.options.serverUrl.replace(/\/+$/, '');
    const res = await fetch(`${baseUrl}/v1/handshake`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(reqBody),
    });
    if (!res.ok) {
      const msg = `HZN handshake rejected (${res.status}): ${await res.text()}`;
      this.lastError = msg;
      this.emitState();
      throw new Error(msg);
    }

    const body = (await res.json()) as HznHandshakeResponse;
    const salt = Buffer.from(body.saltB64, 'base64');
    this.sessionKey = deriveHznSessionKey(privateKey, body.serverPublicKeyB64, salt);
    this.sessionId = body.sessionId;
    this.maxVoiceDistance = body.maxVoiceDistance;
    this.keepAliveMs = body.keepAliveMs;
    const parsedUrl = new URL(baseUrl);
    this.udpTarget = { host: parsedUrl.hostname, port: body.udpPort };

    await this.startUdp();
  }

  sendMicFrame(opusData: Buffer, whispering: boolean): void {
    if (!this.connected) {
      return;
    }
    this.stopSent = false;
    this.sendEncrypted({
      id: HznPacketId.VoiceTx,
      seq: this.audioSeq++,
      whispering,
      opusData,
    });
  }

  sendStopTalking(): void {
    if (this.stopSent || !this.connected) {
      return;
    }
    this.stopSent = true;
    this.sendEncrypted({
      id: HznPacketId.VoiceTx,
      seq: this.audioSeq++,
      whispering: false,
      opusData: Buffer.alloc(0),
    });
  }

  setClientState(muted: boolean, disabled: boolean): void {
    const changed = this.muted !== muted || this.disabled !== disabled;
    this.muted = muted;
    this.disabled = disabled;
    if (changed && this.connected) {
      this.sendEncrypted({ id: HznPacketId.StateSync, muted, disabled });
    }
  }

  updatePosition(pos: Vec3, dimension: string): void {
    if (!this.connected) {
      return;
    }
    this.sendEncrypted({
      id: HznPacketId.PositionUpdate,
      pos,
      dimension,
    });
  }

  createGroup(name: string, password: string | undefined, groupType: GroupType): void {
    if (!this.connected) {
      return;
    }
    this.sendEncrypted({
      id: HznPacketId.GroupCmd,
      op: 0,
      jsonPayload: JSON.stringify({ name, password, groupType }),
    });
  }

  joinGroup(groupId: string, password?: string): void {
    if (!this.connected) {
      return;
    }
    this.sendEncrypted({
      id: HznPacketId.GroupCmd,
      op: 1,
      jsonPayload: JSON.stringify({ groupId, password }),
    });
  }

  leaveGroup(): void {
    if (!this.connected) {
      return;
    }
    this.sendEncrypted({
      id: HznPacketId.GroupCmd,
      op: 2,
      jsonPayload: '{}',
    });
  }

  disconnect(): void {
    if (this.authTimer) {
      clearInterval(this.authTimer);
      this.authTimer = null;
    }
    if (this.keepAliveTimer) {
      clearInterval(this.keepAliveTimer);
      this.keepAliveTimer = null;
    }
    if (this.socket) {
      try {
        this.socket.close();
      } catch {
        // Ignore already-closed socket
      }
      this.socket = null;
    }
    const wasConnected = this.connected;
    this.connected = false;
    this.sessionKey = null;
    this.txCounter = 0n;
    if (wasConnected) {
      this.emit('disconnected');
    }
    this.emitState();
  }

  private async startUdp(): Promise<void> {
    const sock = dgram.createSocket('udp4');
    this.socket = sock;
    sock.on('message', (raw) => this.handleDatagram(raw));
    sock.on('error', (err) => {
      this.lastError = err.message;
      this.emit('notice', 'error', err.message);
      this.disconnect();
    });

    await new Promise<void>((resolve) => sock.bind(0, resolve));

    const sendPing = () => {
      this.sendEncrypted({
        id: HznPacketId.AuthPing,
        clientTimeMs: BigInt(Date.now()),
      });
    };
    sendPing();

    this.authTimer = setInterval(() => {
      if (this.connected) {
        if (this.authTimer) {
          clearInterval(this.authTimer);
          this.authTimer = null;
        }
        return;
      }
      sendPing();
    }, 500);
    this.authTimer.unref();

    this.keepAliveTimer = setInterval(() => {
      if (!this.connected) {
        return;
      }
      this.sendEncrypted({ id: HznPacketId.KeepAlive });
      if (Date.now() - this.lastRxMs > this.keepAliveMs * 10) {
        this.lastError = 'HZN UDP keep-alive timeout';
        this.disconnect();
      }
    }, this.keepAliveMs);
    this.keepAliveTimer.unref();
  }

  private sendEncrypted(msg: Parameters<typeof encodeHznInner>[0]): void {
    if (!this.socket || !this.sessionKey || !this.udpTarget) {
      return;
    }
    const plaintext = encodeHznInner(msg);
    const counter = this.txCounter++;
    const packet = sealHznPacket(
      this.sessionKey,
      this.sessionId,
      HznDirection.ClientToServer,
      counter,
      plaintext,
    );
    this.socket.send(packet, this.udpTarget.port, this.udpTarget.host);
  }

  private handleDatagram(raw: Buffer): void {
    if (!this.sessionKey) {
      return;
    }
    try {
      const opened = openHznPacket(this.sessionKey, HznDirection.ServerToClient, raw);
      if (opened.sessionId !== this.sessionId || !this.rxReplay.accept(opened.counter)) {
        return;
      }
      this.lastRxMs = Date.now();
      const msg = decodeHznInner(opened.plaintext);
      switch (msg.id) {
        case HznPacketId.AuthPong: {
          if (!this.connected) {
            this.connected = true;
            this.lastError = undefined;
            if (this.authTimer) {
              clearInterval(this.authTimer);
              this.authTimer = null;
            }
            this.sendEncrypted({
              id: HznPacketId.StateSync,
              muted: this.muted,
              disabled: this.disabled,
            });
            this.emit('connected');
            this.emitState();
          }
          break;
        }
        case HznPacketId.VoiceRx: {
          const kind = msg.kind === 1 ? 'group' : msg.kind === 2 ? 'location' : 'player';
          this.emit('audio', {
            channelId: msg.senderUuid,
            senderUuid: msg.senderUuid,
            opusData: msg.opusData,
            sequence: BigInt(msg.seq),
            kind,
            whispering: msg.whispering,
            distance: msg.maxDistance,
          });
          break;
        }
        case HznPacketId.StateSync: {
          if (msg.jsonPeers) {
            this.players = JSON.parse(msg.jsonPeers) as VoicePlayerView[];
            this.emitState();
          }
          break;
        }
        case HznPacketId.GroupEvent: {
          const ev = JSON.parse(msg.jsonPayload) as {
            groups: VoiceGroupView[];
            myGroupId?: string;
            error?: string;
          };
          this.groups = ev.groups ?? [];
          this.myGroupId = ev.myGroupId;
          if (ev.error) {
            this.emit('notice', 'warn', ev.error);
          }
          this.emitState();
          break;
        }
        default:
          break;
      }
    } catch {
      // Drop malformed or tampered UDP datagrams silently
    }
  }

  private emitState(): void {
    this.emit('state', this.getSnapshot());
  }
}
