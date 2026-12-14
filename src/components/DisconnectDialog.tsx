import { Ban, UserX } from "lucide-react";
import { toast } from "sonner";
import { api, type TunnelInfo } from "@/api";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { useI18n } from "@/i18n";

/** Host: kick one joiner (it may join again with the code) or ban it until the share stops. */
export function DisconnectDialog({ info, peer, onClose }: { info: TunnelInfo; peer: string | null; onClose: () => void }) {
  const { t } = useI18n();

  async function remove(ban: boolean) {
    if (!peer) return;
    try {
      await api.disconnect(info.id, peer, ban);
      toast.success(t(ban ? "disconnect.banned" : "disconnect.kicked"));
      onClose();
    } catch (e) {
      toast.error(t("disconnect.failed"), { description: String(e) });
    }
  }

  return (
    <Dialog open={peer !== null} onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="max-w-[calc(100%-2rem)] sm:max-w-md">
        <DialogHeader>
          <DialogTitle>{t("disconnect.title")}</DialogTitle>
          <DialogDescription>{t("disconnect.text", { peer: (peer ?? "").slice(0, 10) })}</DialogDescription>
        </DialogHeader>

        <ul className="space-y-1.5 text-xs text-muted-foreground">
          <li className="flex gap-2">
            <UserX className="mt-px size-3.5 shrink-0" />
            {t("disconnect.kickText")}
          </li>
          <li className="flex gap-2">
            <Ban className="mt-px size-3.5 shrink-0 text-destructive" />
            {t("disconnect.banText")}
          </li>
        </ul>

        <DialogFooter className="flex-wrap">
          <Button variant="outline" onClick={onClose}>
            {t("disconnect.cancel")}
          </Button>
          <Button variant="outline" autoFocus onClick={() => remove(false)}>
            <UserX />
            {t("disconnect.kick")}
          </Button>
          <Button variant="destructive" onClick={() => remove(true)}>
            <Ban />
            {t("disconnect.ban")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
