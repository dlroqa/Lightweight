/**
 * The only bridge between the panel and the shell.
 *
 * Deliberately tiny. The panel is a web page that works unchanged in a browser,
 * so anything exposed here has to be optional — a feature the panel can do
 * without is a feature it can have in both builds.
 */

import { contextBridge, ipcRenderer } from "electron";

import type { GatewayState } from "./gateway.js";

contextBridge.exposeInMainWorld("hermesShell", {
  /** True only inside the desktop shell, so the panel can tell. */
  present: true,
  current: (): Promise<GatewayState> => ipcRenderer.invoke("gateway:current"),
  /** Restart the gateway this shell owns, so a new bind configuration applies. */
  restart: (): Promise<GatewayState> => ipcRenderer.invoke("gateway:restart"),
  /** Choose a directory on this machine; `null` when cancelled. */
  pickDirectory: (defaultPath?: string): Promise<string | null> =>
    ipcRenderer.invoke("storage:pick-directory", defaultPath),
  /** Choose a .gguf file on this machine; its absolute path, or `null` when cancelled. */
  pickModelFile: (defaultPath?: string): Promise<string | null> =>
    ipcRenderer.invoke("models:pick-file", defaultPath),
  /** Whether the gateway that reported `instance` runs on this machine. */
  sameMachine: (instance: { id: string; marker: string }): Promise<boolean> =>
    ipcRenderer.invoke("storage:same-machine", instance),
  onState: (listener: (state: GatewayState) => void): (() => void) => {
    const handler = (_event: unknown, state: GatewayState) => listener(state);
    ipcRenderer.on("gateway:state", handler);
    return () => ipcRenderer.removeListener("gateway:state", handler);
  },
});
