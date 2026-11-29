/**
 * Packet IDs for Minecraft Java Edition 26.3 (Protocol 777), verified against
 * Horizon's protocol table (`horizon-protocol/src/ids.rs`).
 */

export const MC_PROTOCOL_26_3 = 777;

export type ConnectionPhase = 'handshaking' | 'status' | 'login' | 'configuration' | 'play';

export interface PhasePacketIds {
  login: {
    s2c: { disconnect: number; hello: number; loginFinished: number; compression: number };
    c2s: { hello: number; loginAcknowledged: number };
  };
  configuration: {
    s2c: { customPayload: number; finishConfiguration: number };
    c2s: { customPayload: number; finishConfiguration: number };
  };
  play: {
    s2c: { customPayload: number; startConfiguration: number };
    c2s: { customPayload: number; configurationAcknowledged: number };
  };
}

export const PROTOCOL_777_IDS: PhasePacketIds = {
  login: {
    s2c: { disconnect: 0, hello: 1, loginFinished: 2, compression: 3 },
    c2s: { hello: 0, loginAcknowledged: 3 },
  },
  configuration: {
    s2c: { customPayload: 1, finishConfiguration: 3 },
    c2s: { customPayload: 2, finishConfiguration: 3 },
  },
  play: {
    s2c: { customPayload: 24, startConfiguration: 120 },
    c2s: { customPayload: 22, configurationAcknowledged: 16 },
  },
};

export function getPacketIdsForProtocol(_protocolVersion: number): PhasePacketIds {
  // Currently targets MC 26.3 (protocol 777); 26.1/26.2 share identical login/config custom_payload IDs.
  return PROTOCOL_777_IDS;
}
