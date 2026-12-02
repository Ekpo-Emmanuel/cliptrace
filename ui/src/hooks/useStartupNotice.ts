import { useCallback, useEffect, useState } from "react";
import type { CliptraceApi } from "../api";

/** Shows the "now starts with Windows" note once after an upgrade, until dismissed. */
export function useStartupNotice(api: CliptraceApi | null) {
  const [open, setOpen] = useState(false);

  useEffect(() => {
    if (!api) return;
    void api
      .getSettings()
      .then((s) => setOpen(s.autostart_notice))
      .catch(() => {});
  }, [api]);

  const dismiss = useCallback(() => {
    setOpen(false);
    // If saving fails the note simply shows again next launch, which is harmless.
    api?.updateSettings({ autostart_notice_dismissed: true }).catch(() => {});
  }, [api]);

  return { open, dismiss };
}
