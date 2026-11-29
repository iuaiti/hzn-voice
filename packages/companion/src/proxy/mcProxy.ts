import { EventEmitter } from 'node:events';
import net from 'node:net';
import { ByteReader, ByteWriter } from '@hzn-voice/protocol-common';
import { encodeMcPacket, McPacketFramer, type DecodedMcFrame } from './framing.js';
import {
  getPacketIdsForProtocol,
  MC_PROTOCOL_26_3,
  type ConnectionPhase,
  type PhasePacketIds,
} from './protocol777.js';

export const HZN_IPC_CHANNEL = 'hzn_voice:ipc';
export const REGISTER_CHANNEL = 'minecraft:register';

export interface McProxyOptions {
  listenHost?: string;
  listenPort?: number;
  targetHost: string;
  targetPort: number;
}

export interface ProxySessionInfo {
  protocolVersion: number;
  playerUuid?: string;
  playerName?: string;
  onlineModePassthrough: boolean;
}

export interface McProxyEvents {
  listening: [port: number, host: string];
  clientConnected: [info: ProxySessionInfo];
  onlineModePassthrough: [info: ProxySessionInfo];
  loginSuccess: [playerUuid: string, playerName: string];
  enterPlay: [info: ProxySessionInfo];
  registerChannels: [side: 'client' | 'server', channels: string[]];
  svcPayload: [side: 'client' | 'server', channel: string, data: Buffer];
  ipcPayload: [data: Buffer];
  clientDisconnected: [];
  error: [err: Error];
}

function parseRegisterChannels(data: Buffer): string[] {
  return data
    .toString('utf8')
    .split('\0')
    .map((c) => c.trim())
    .filter((c) => c.length > 0);
}

export function encodeRegisterChannels(channels: string[]): Buffer {
  return Buffer.from(channels.join('\0'), 'utf8');
}

function decodeCustomPayloadBody(body: Buffer): { channel: string; data: Buffer } {
  const reader = new ByteReader(body);
  const channel = reader.readString(32767);
  const data = reader.readRemaining();
  return { channel, data };
}

function encodeCustomPayloadBody(channel: string, data: Uint8Array): Buffer {
  return new ByteWriter().writeString(channel, 32767).writeBytes(data).toBuffer();
}

/**
 * Transparent pass-through Minecraft 26.3 (Protocol 777) TCP proxy.
 *
 * - Offline/LAN servers: inspects custom_payload (`voicechat:*`, `minecraft:register`,
 *   and in-band `hzn_voice:ipc`), forwarding all other game packets byte-for-byte.
 * - Online-mode servers: upon observing `login.hello` (encryption request), forwards
 *   it untouched and switches immediately to raw TCP pipe passthrough so Horizon
 *   completes Mojang authentication natively without requiring a second login.
 */
export class McProxy extends EventEmitter<McProxyEvents> {
  private server: net.Server | null = null;
  private activeClient: net.Socket | null = null;
  private activeUpstream: net.Socket | null = null;
  private activeSession: ProxySessionInfo | null = null;
  private activePhase: ConnectionPhase = 'handshaking';
  private activeIds: PhasePacketIds = getPacketIdsForProtocol(MC_PROTOCOL_26_3);
  private compressionThreshold = -1;
  private passthroughRaw = false;

  constructor(private readonly options: McProxyOptions) {
    super();
  }

  async start(): Promise<{ host: string; port: number }> {
    if (this.server) {
      throw new Error('McProxy already started');
    }
    const listenHost = this.options.listenHost ?? '127.0.0.1';
    const listenPort = this.options.listenPort ?? 25566;

    this.server = net.createServer((clientSock) => {
      this.handleClientConnection(clientSock);
    });
    this.server.on('error', (err) => this.emit('error', err));

    await new Promise<void>((resolve, reject) => {
      const s = this.server!;
      const onError = (err: Error) => {
        s.off('listening', onListen);
        reject(err);
      };
      const onListen = () => {
        s.off('error', onError);
        resolve();
      };
      s.once('error', onError);
      s.once('listening', onListen);
      s.listen(listenPort, listenHost);
    });

    const addr = this.server.address() as net.AddressInfo;
    this.emit('listening', addr.port, addr.address);
    return { host: addr.address, port: addr.port };
  }

  async stop(): Promise<void> {
    this.closeActiveConnection();
    if (!this.server) {
      return;
    }
    const s = this.server;
    this.server = null;
    await new Promise<void>((resolve) => s.close(() => resolve()));
  }

  getActiveSession(): ProxySessionInfo | null {
    return this.activeSession ? { ...this.activeSession } : null;
  }

  isInPlayUnencrypted(): boolean {
    return (
      this.activeClient !== null &&
      this.activeUpstream !== null &&
      !this.passthroughRaw &&
      this.activePhase === 'play'
    );
  }

  sendServerboundCustomPayload(channel: string, data: Uint8Array): boolean {
    if (!this.isInPlayUnencrypted() || !this.activeUpstream) {
      return false;
    }
    const body = encodeCustomPayloadBody(channel, data);
    const packet = encodeMcPacket(
      this.activeIds.play.c2s.customPayload,
      body,
      this.compressionThreshold,
    );
    this.activeUpstream.write(packet);
    return true;
  }

  sendClientboundCustomPayload(channel: string, data: Uint8Array): boolean {
    if (!this.isInPlayUnencrypted() || !this.activeClient) {
      return false;
    }
    const body = encodeCustomPayloadBody(channel, data);
    const packet = encodeMcPacket(
      this.activeIds.play.s2c.customPayload,
      body,
      this.compressionThreshold,
    );
    this.activeClient.write(packet);
    return true;
  }

  private closeActiveConnection(): void {
    this.activeClient?.destroy();
    this.activeUpstream?.destroy();
    this.activeClient = null;
    this.activeUpstream = null;
    this.activeSession = null;
    this.activePhase = 'handshaking';
    this.compressionThreshold = -1;
    this.passthroughRaw = false;
  }

  private handleClientConnection(clientSock: net.Socket): void {
    this.closeActiveConnection();

    clientSock.setNoDelay(true);
    const upstreamSock = net.createConnection({
      host: this.options.targetHost,
      port: this.options.targetPort,
    });
    upstreamSock.setNoDelay(true);

    this.activeClient = clientSock;
    this.activeUpstream = upstreamSock;
    this.activePhase = 'handshaking';
    this.compressionThreshold = -1;
    this.passthroughRaw = false;
    this.activeSession = {
      protocolVersion: MC_PROTOCOL_26_3,
      onlineModePassthrough: false,
    };

    const c2sFramer = new McPacketFramer();
    const s2cFramer = new McPacketFramer();
    let closed = false;

    const cleanup = () => {
      if (closed) {
        return;
      }
      closed = true;
      clientSock.destroy();
      upstreamSock.destroy();
      if (this.activeClient === clientSock) {
        this.activeClient = null;
        this.activeUpstream = null;
        this.activeSession = null;
        this.emit('clientDisconnected');
      }
    };

    const enableRawPassthrough = (reasonOnlineMode: boolean) => {
      if (this.passthroughRaw) {
        return;
      }
      this.passthroughRaw = true;
      const pendingC2s = c2sFramer.drainUnparsed();
      if (pendingC2s.length > 0) {
        upstreamSock.write(pendingC2s);
      }
      const pendingS2c = s2cFramer.drainUnparsed();
      if (pendingS2c.length > 0) {
        clientSock.write(pendingS2c);
      }
      if (reasonOnlineMode && this.activeSession) {
        this.activeSession.onlineModePassthrough = true;
        this.emit('onlineModePassthrough', { ...this.activeSession });
      }
    };

    clientSock.on('data', (chunk: Buffer) => {
      if (this.passthroughRaw) {
        upstreamSock.write(chunk);
        return;
      }
      try {
        c2sFramer.append(chunk);
        while (!this.passthroughRaw) {
          const frame = c2sFramer.nextFrame();
          if (!frame) {
            break;
          }
          const shouldForward = this.processClientFrame(frame, enableRawPassthrough);
          if (shouldForward) {
            upstreamSock.write(frame.rawFrame);
          }
        }
      } catch (err) {
        this.emit('error', err instanceof Error ? err : new Error(String(err)));
        cleanup();
      }
    });

    upstreamSock.on('data', (chunk: Buffer) => {
      if (this.passthroughRaw) {
        clientSock.write(chunk);
        return;
      }
      try {
        s2cFramer.append(chunk);
        while (!this.passthroughRaw) {
          const frame = s2cFramer.nextFrame();
          if (!frame) {
            break;
          }
          const forward = this.processServerFrame(
            frame,
            c2sFramer,
            s2cFramer,
            enableRawPassthrough,
          );
          if (forward) {
            clientSock.write(frame.rawFrame);
          }
        }
      } catch (err) {
        this.emit('error', err instanceof Error ? err : new Error(String(err)));
        cleanup();
      }
    });

    clientSock.on('close', cleanup);
    upstreamSock.on('close', cleanup);
    clientSock.on('error', (err) => {
      if (!closed) {
        this.emit('error', err);
      }
      cleanup();
    });
    upstreamSock.on('error', (err) => {
      if (!closed) {
        this.emit('error', err);
      }
      cleanup();
    });

    this.emit('clientConnected', { ...this.activeSession });
  }

  private processClientFrame(
    frame: DecodedMcFrame,
    enableRawPassthrough: (onlineMode: boolean) => void,
  ): boolean {
    switch (this.activePhase) {
      case 'handshaking': {
        if (frame.packetId === 0) {
          const r = new ByteReader(frame.body);
          const protocolVersion = r.readVarInt();
          r.readString(255); // server address
          r.readUInt16(); // port
          const nextState = r.readVarInt();
          if (this.activeSession) {
            this.activeSession.protocolVersion = protocolVersion;
          }
          this.activeIds = getPacketIdsForProtocol(protocolVersion);
          const rewrittenBody = new ByteWriter()
            .writeVarInt(protocolVersion)
            .writeString(this.options.targetHost, 255)
            .writeUInt16(this.options.targetPort)
            .writeVarInt(nextState)
            .toBuffer();
          this.activeUpstream?.write(encodeMcPacket(0, rewrittenBody, -1));
          if (nextState === 1) {
            this.activePhase = 'status';
            enableRawPassthrough(false);
          } else {
            this.activePhase = 'login';
          }
          return false;
        }
        return true;
      }
      case 'login': {
        if (frame.packetId === this.activeIds.login.c2s.loginAcknowledged) {
          this.activePhase = 'configuration';
        }
        return true;
      }
      case 'configuration': {
        if (frame.packetId === this.activeIds.configuration.c2s.customPayload) {
          const { channel, data } = decodeCustomPayloadBody(frame.body);
          this.handleCustomPayload('client', channel, data);
        } else if (frame.packetId === this.activeIds.configuration.c2s.finishConfiguration) {
          this.activePhase = 'play';
          if (this.activeSession) {
            this.emit('enterPlay', { ...this.activeSession });
          }
        }
        return true;
      }
      case 'play': {
        if (frame.packetId === this.activeIds.play.c2s.configurationAcknowledged) {
          this.activePhase = 'configuration';
          return true;
        }
        if (frame.packetId === this.activeIds.play.c2s.customPayload) {
          const { channel, data } = decodeCustomPayloadBody(frame.body);
          if (channel === HZN_IPC_CHANNEL) {
            // In-band IPC belongs strictly between HMod WASM and Companion; never leak to MC server.
            this.emit('ipcPayload', data);
            return false;
          }
          this.handleCustomPayload('client', channel, data);
        }
        return true;
      }
      case 'status':
        return true;
    }
  }

  private processServerFrame(
    frame: DecodedMcFrame,
    c2sFramer: McPacketFramer,
    s2cFramer: McPacketFramer,
    enableRawPassthrough: (onlineMode: boolean) => void,
  ): boolean {
    switch (this.activePhase) {
      case 'login': {
        if (frame.packetId === this.activeIds.login.s2c.compression) {
          const threshold = new ByteReader(frame.body).readVarInt();
          this.compressionThreshold = threshold;
          c2sFramer.setCompressionThreshold(threshold);
          s2cFramer.setCompressionThreshold(threshold);
        } else if (frame.packetId === this.activeIds.login.s2c.hello) {
          // Server requested encryption (online-mode). Forward this packet intact and
          // immediately switch to raw passthrough so Horizon handles Mojang auth directly.
          this.activeClient?.write(frame.rawFrame);
          enableRawPassthrough(true);
          return false;
        } else if (frame.packetId === this.activeIds.login.s2c.loginFinished) {
          try {
            const r = new ByteReader(frame.body);
            const uuid = r.readUuid();
            const username = r.readString(16);
            if (this.activeSession) {
              this.activeSession.playerUuid = uuid;
              this.activeSession.playerName = username;
            }
            this.emit('loginSuccess', uuid, username);
          } catch {
            // Keep pass-through resilient if login_finished format changes in future snapshots.
          }
        }
        return true;
      }
      case 'configuration': {
        if (frame.packetId === this.activeIds.configuration.s2c.customPayload) {
          const { channel, data } = decodeCustomPayloadBody(frame.body);
          this.handleCustomPayload('server', channel, data);
        }
        return true;
      }
      case 'play': {
        if (frame.packetId === this.activeIds.play.s2c.customPayload) {
          const { channel, data } = decodeCustomPayloadBody(frame.body);
          if (channel === HZN_IPC_CHANNEL) {
            return false;
          }
          this.handleCustomPayload('server', channel, data);
        }
        return true;
      }
      case 'handshaking':
      case 'status':
        return true;
    }
  }

  private handleCustomPayload(side: 'client' | 'server', channel: string, data: Buffer): void {
    if (channel === REGISTER_CHANNEL) {
      const channels = parseRegisterChannels(data);
      if (channels.length > 0) {
        this.emit('registerChannels', side, channels);
      }
      return;
    }
    if (channel.startsWith('voicechat:')) {
      this.emit('svcPayload', side, channel, data);
    }
  }
}
