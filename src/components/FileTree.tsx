import { useEffect, useState } from "react";
import { ChevronDown, ChevronRight, FileCode2, Folder } from "lucide-react";
import type { FileEntry } from "../../shared/types";
import { api, useStore } from "../lib/store";

export default function FileTree({
  parent = "",
  depth = 0,
  onOpen,
}: {
  parent?: string;
  depth?: number;
  onOpen: (path: string) => void;
}) {
  const sessionId = useStore((s) => s.session?.id);
  const revision = useStore((s) => s.revision);
  const [entries, setEntries] = useState<FileEntry[]>([]);
  const [folders, setFolders] = useState<Set<string>>(new Set());
  const [error, setError] = useState("");
  useEffect(() => {
    if (!sessionId) return;
    let live = true;
    void api
      .rpc<FileEntry[]>("files.list", { session_id: sessionId, path: parent })
      .then((data) => {
        if (live) {
          setEntries(data);
          setError("");
        }
      })
      .catch((e) => {
        if (live) setError(e.message);
      });
    return () => {
      live = false;
    };
  }, [sessionId, parent, revision]);
  if (error) return <p className="tree-error">{error}</p>;
  return (
    <div>
      {entries.map((entry) => (
        <div key={entry.path}>
          <button
            className="file-row"
            style={{ paddingLeft: 18 + depth * 14 }}
            onClick={() =>
              entry.directory
                ? setFolders((previous) => {
                    const next = new Set(previous);
                    if (next.has(entry.path)) next.delete(entry.path);
                    else next.add(entry.path);
                    return next;
                  })
                : onOpen(entry.path)
            }
          >
            <span className="file-chevron">
              {entry.directory &&
                (folders.has(entry.path) ? (
                  <ChevronDown size={12} />
                ) : (
                  <ChevronRight size={12} />
                ))}
            </span>
            {entry.directory ? <Folder size={15} /> : <FileCode2 size={14} />}
            <span>{entry.name}</span>
          </button>
          {entry.directory && folders.has(entry.path) && (
            <FileTree parent={entry.path} depth={depth + 1} onOpen={onOpen} />
          )}
        </div>
      ))}
    </div>
  );
}
