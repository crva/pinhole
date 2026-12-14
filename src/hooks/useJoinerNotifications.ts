import { sendNotification } from "@tauri-apps/plugin-notification";
import { useEffect, useRef } from "react";
import { api, type JoinerEvent } from "@/api";
import { useI18n } from "@/i18n";
import { getNotify } from "@/lib/settings";

/**
 * After a notification, how long the next ones of the same kind for the same share are
 * held back, then shown as one summary. Someone with the code could otherwise flood the
 * host with notifications by joining and leaving, or getting refused, in a loop.
 */
const GROUP_MS = 60_000;

/** Notifications held back for one share and kind. */
interface Group {
  held: number;
  timer: ReturnType<typeof setTimeout>;
}

/**
 * Shows a system notification when a share's joiner comes, goes or is refused, so the
 * host hears of it while Pinhole runs in the tray. Not while the window has the focus:
 * the list already shows it.
 */
export function useJoinerNotifications() {
  const { t } = useI18n();
  // Read when a summary is due, so that changing language doesn't drop the groups.
  const tRef = useRef(t);
  useEffect(() => {
    tRef.current = t;
  }, [t]);

  useEffect(() => {
    const groups = new Map<string, Group>();
    const quiet = () => !getNotify() || document.hasFocus();

    // Holds back what comes next for this share and kind, then sums it up. A summary
    // starts a new group, so a flood shows at most one notification per `GROUP_MS`.
    const hold = (key: string, kind: JoinerEvent["kind"], share: string) => {
      const group: Group = {
        held: 0,
        timer: setTimeout(() => {
          groups.delete(key);
          if (group.held === 0 || quiet()) return;
          const t = tRef.current;
          sendNotification({
            title: t(`notify.${kind}More`, { count: group.held, share }),
            body: t(kind === "refused" ? "notify.refusedText" : "notify.moreText"),
          });
          hold(key, kind, share);
        }, GROUP_MS),
      };
      groups.set(key, group);
    };

    const show = (e: JoinerEvent) => {
      if (quiet()) return;
      const key = `${e.id}:${e.kind}`;
      const group = groups.get(key);
      if (group) {
        group.held += 1;
        return;
      }
      const t = tRef.current;
      const share = `${e.proto.toUpperCase()} ${e.port}`;
      sendNotification({
        title: t(`notify.${e.kind}`, { share }),
        body: t(`notify.${e.kind}Text`, { peer: e.peer.slice(0, 10), share }),
      });
      hold(key, e.kind, share);
    };

    const unlisten = api.onJoiner(show).catch(() => () => {});
    return () => {
      unlisten.then((stop) => stop());
      for (const group of groups.values()) clearTimeout(group.timer);
    };
  }, []);
}
