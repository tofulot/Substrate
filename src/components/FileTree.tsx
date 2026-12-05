import { useEffect, useState } from "react";
import { ChevronDown, ChevronRight, FileCode2, Folder } from "lucide-react";
import type { FileEntry, FilePage } from "../../shared/types";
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
  const [page, setPage] = useState<Omit<FilePage, "entries"> | null>(null);
  const [loadingMore, setLoadingMore] = useState(false);
  const [folders, setFolders] = useState<Set<string>>(new Set());
  const [error, setError] = useState("");
  useEffect(() => {
    if (!sessionId) return;
    let live = true;
    void api
      .rpc<FilePage>("files.list", { session_id: sessionId, path: parent })
      .then(({ entries, ...rest }) => {
        if (live) {
          setEntries(entries);
          setPage(rest);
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
  // Large folders arrive a page at a time; append the next page on request.
  const loadMore = () => {
    if (!sessionId || page?.next_offset == null) return;
    setLoadingMore(true);
    void api
      .rpc<FilePage>("files.list", {
        session_id: sessionId,
        path: parent,
        offset: page.next_offset,
      })
      .then(({ entries: more, ...rest }) => {
        setEntries((previous) => {
          // A file added or removed between pages can shift one over.
          const seen = new Set(previous.map((entry) => entry.path));
          return [
            ...previous,
            ...more.filter((entry) => !seen.has(entry.path)),
          ];
        });
        setPage(rest);
      })
      .catch((e) => setError(e.message))
      .finally(() => setLoadingMore(false));
  };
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
      {page?.next_offset != null && (
        <button
          className="file-row file-more"
          style={{ paddingLeft: 18 + depth * 14 }}
          onClick={loadMore}
          disabled={loadingMore}
        >
          <span className="file-chevron" />
          <span>
            {loadingMore
              ? "Loading…"
              : `Show more (${(page.total - entries.length).toLocaleString()} not shown)`}
          </span>
        </button>
      )}
      {page?.scan_limited && page.next_offset == null && (
        <p className="tree-error">
          This folder has more entries than Substrate lists.
        </p>
      )}
    </div>
  );
}
