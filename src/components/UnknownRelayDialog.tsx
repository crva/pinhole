import { Plug, TriangleAlert } from "lucide-react";
import { useState } from "react";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { useI18n } from "@/i18n";
import { isValidRelay } from "@/lib/settings";

/**
 * Before joining through addresses that aren't n0's relays or trusted ones (an
 * `unknown_relay` error): usually the host's own relay, but a hand-made code can point
 * anywhere, such as a device on the joiner's network. The addresses come from the code,
 * so they are shown as plain text only.
 */
export function UnknownRelayDialog({
  addresses,
  onCancel,
  onConfirm,
}: {
  /** null: closed. */
  addresses: string[] | null;
  onCancel: () => void;
  /** `trust`: relays not to ask about again. */
  onConfirm: (trust: string[]) => void;
}) {
  const { t } = useI18n();
  const [remember, setRemember] = useState(false);
  // A code made by Pinhole holds one plain relay URL: anything else was edited by hand,
  // and can't be trusted for good.
  const handmade = !!addresses?.some((a) => !isValidRelay(a));

  return (
    <Dialog
      open={addresses !== null}
      onOpenChange={(open) => {
        if (!open) onCancel();
        setRemember(false);
      }}
    >
      <DialogContent className="max-w-[calc(100%-2rem)] sm:max-w-md">
        <DialogHeader>
          <DialogTitle>{t("unknownRelay.title")}</DialogTitle>
          <DialogDescription>{t("unknownRelay.text")}</DialogDescription>
        </DialogHeader>

        <ul className="space-y-1 rounded-lg border bg-muted/40 p-2.5 font-mono text-xs break-all">
          {addresses?.map((a) => (
            <li key={a}>{a}</li>
          ))}
        </ul>

        {handmade ? (
          <div className="flex gap-2 rounded-lg border border-destructive/40 bg-destructive/10 p-2.5 text-xs">
            <TriangleAlert className="mt-0.5 size-3.5 shrink-0 text-destructive" />
            <p>{t("unknownRelay.handmade")}</p>
          </div>
        ) : (
          <p className="text-xs text-muted-foreground">{t("unknownRelay.usual")}</p>
        )}

        {!handmade && (
          <label className="flex cursor-pointer items-center gap-2 text-xs">
            <input
              type="checkbox"
              className="size-3.5 accent-primary"
              checked={remember}
              onChange={(e) => setRemember(e.target.checked)}
            />
            {t("unknownRelay.remember")}
          </label>
        )}

        <DialogFooter>
          <Button variant="outline" autoFocus onClick={onCancel}>
            {t("unknownRelay.cancel")}
          </Button>
          <Button
            variant={handmade ? "destructive" : "default"}
            onClick={() => onConfirm(remember && !handmade ? (addresses ?? []) : [])}
          >
            <Plug />
            {t("unknownRelay.connect")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
