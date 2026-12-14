import { sendNotification } from "@tauri-apps/plugin-notification";
import { useEffect } from "react";
import { api, type JoinerEvent } from "@/api";
import { useI18n } from "@/i18n";
import { getNotify } from "@/lib/settings";

/**
 * Shows a system notification when a share's joiner comes, goes or is refused, so the
 * host hears of it while Pinhole runs in the tray. Not while the window has the focus:
 * the list already shows it.
 */
export function useJoinerNotifications() {
  const { t } = useI18n();

  useEffect(() => {
    const show = (e: JoinerEvent) => {
      if (!getNotify() || document.hasFocus()) return;
      const share = `${e.proto.toUpperCase()} ${e.port}`;
      const peer = e.peer.slice(0, 10);
      sendNotification({
        title: t(`notify.${e.kind}`, { share }),
        body: t(`notify.${e.kind}Text`, { peer, share }),
      });
    };
    const unlisten = api.onJoiner(show).catch(() => () => {});
    return () => {
      unlisten.then((stop) => stop());
    };
  }, [t]);
}
