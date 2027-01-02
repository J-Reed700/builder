import { create } from 'zustand';

export interface ConnectionState {
  connected: boolean;
  connecting: boolean;
  demoMode: boolean;
  gatewayMode: boolean;
  gatewayStateText: string | null;
  gatewayPaused: boolean;
  pairingCommand: string | null;
  bannerError: string | null;
  sseLive: boolean;
  setConnected: (connected: boolean) => void;
  setConnecting: (connecting: boolean) => void;
  setDemoMode: (demoMode: boolean) => void;
  setGatewayMode: (gatewayMode: boolean) => void;
  setGatewayStateText: (text: string | null) => void;
  setGatewayPaused: (paused: boolean) => void;
  setPairingCommand: (cmd: string | null) => void;
  setBannerError: (
    err: string | null | ((prev: string | null) => string | null),
  ) => void;
  setSseLive: (live: boolean) => void;
  resetOnDisconnect: (gatewayMode: boolean) => void;
}

export const useConnectionStore = create<ConnectionState>((set) => ({
  connected: false,
  connecting: true,
  demoMode: false,
  gatewayMode: false,
  gatewayStateText: null,
  gatewayPaused: false,
  pairingCommand: null,
  bannerError: null,
  sseLive: false,
  setConnected: (connected) => set({ connected }),
  setConnecting: (connecting) => set({ connecting }),
  setDemoMode: (demoMode) => set({ demoMode }),
  setGatewayMode: (gatewayMode) => set({ gatewayMode }),
  setGatewayStateText: (gatewayStateText) => set({ gatewayStateText }),
  setGatewayPaused: (gatewayPaused) => set({ gatewayPaused }),
  setPairingCommand: (pairingCommand) => set({ pairingCommand }),
  setBannerError: (err) =>
    set((s) => ({
      bannerError: typeof err === 'function' ? err(s.bannerError) : err,
    })),
  setSseLive: (sseLive) => set({ sseLive }),
  resetOnDisconnect: (gatewayMode) =>
    set({
      connected: false,
      bannerError: null,
      sseLive: false,
      ...(gatewayMode
        ? {
            gatewayPaused: true,
            gatewayStateText: 'Disconnected. Your computer stays paired.',
          }
        : {}),
    }),
}));
