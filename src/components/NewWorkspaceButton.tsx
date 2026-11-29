import * as Dialog from "@radix-ui/react-dialog";
import { useState } from "react";
import { FolderPlus } from "lucide-react";
import { useStore } from "../lib/store";
import { Button } from "./ui/button";

export default function NewWorkspaceButton({
  disabled,
}: {
  disabled: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const [error, setError] = useState("");
  const [creating, setCreating] = useState(false);

  return (
    <Dialog.Root
      open={open}
      onOpenChange={(next) => {
        if (creating) return;
        setOpen(next);
        setName("");
        setError("");
      }}
    >
      <Dialog.Trigger className="new-workspace-button" disabled={disabled}>
        <FolderPlus size={14} /> New folder
      </Dialog.Trigger>
      <Dialog.Portal>
        <Dialog.Overlay className="modal-overlay" />
        <Dialog.Content className="settings-modal">
          <Dialog.Title>New workspace folder</Dialog.Title>
          <Dialog.Description>
            Create and open a workspace in Documents/Substrate/Projects.
          </Dialog.Description>
          <form
            onSubmit={async (event) => {
              event.preventDefault();
              if (creating || !name.trim()) return;
              setCreating(true);
              setError("");
              try {
                await useStore.getState().createProject(name);
                setOpen(false);
              } catch (error) {
                const message =
                  error instanceof Error ? error.message : String(error);
                setError(
                  message.replace(
                    /^Error invoking remote method 'project:create': Error: /u,
                    "",
                  ),
                );
              } finally {
                setCreating(false);
              }
            }}
          >
            <label htmlFor="workspace-folder-name">Folder name</label>
            <div className="key-field">
              <input
                id="workspace-folder-name"
                value={name}
                onChange={(event) => setName(event.target.value)}
                readOnly={creating}
                required
              />
            </div>
            {error && (
              <p className="form-error" role="alert">
                {error}
              </p>
            )}
            <div className="modal-actions">
              <Dialog.Close asChild>
                <Button variant="outline" type="button" disabled={creating}>
                  Cancel
                </Button>
              </Dialog.Close>
              <Button type="submit" disabled={creating || !name.trim()}>
                {creating ? "Creating…" : "Create folder"}
              </Button>
            </div>
          </form>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
