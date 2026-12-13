import { useEffect, useState } from "react";

/**
 * The desktop shell's optional filesystem helpers, shared by the Models page's
 * import path and its storage location. Absent in a plain browser.
 */
export interface FilesystemShell {
  present?: boolean;
  pickDirectory?: (defaultPath?: string) => Promise<string | null>;
  pickModelFile?: (defaultPath?: string) => Promise<string | null>;
  sameMachine?: (instance: { id: string; marker: string }) => Promise<boolean>;
}

export function desktopShell(): FilesystemShell | undefined {
  return (window as unknown as { hermesShell?: FilesystemShell }).hermesShell;
}

/**
 * Whether the shell has proved it shares the gateway's filesystem.
 *
 * `false` until proved, and on any doubt: a missing bridge or instance, or a
 * failed check. A tunnelled gateway on another machine fails the proof, so a
 * picker gated on this never browses the wrong computer.
 */
export function useSameMachine(instance: { id: string; marker: string } | null | undefined): boolean {
  const [same, setSame] = useState(false);
  const id = instance?.id;
  const marker = instance?.marker;
  useEffect(() => {
    const bridge = desktopShell();
    if (!bridge?.sameMachine || !id || !marker) {
      setSame(false);
      return;
    }
    let live = true;
    bridge
      .sameMachine({ id, marker })
      .then((answer) => live && setSame(answer === true))
      .catch(() => live && setSame(false));
    return () => {
      live = false;
    };
  }, [id, marker]);
  return same;
}
