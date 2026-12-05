import { useState } from "react";
import { api, useStore } from "../lib/store";
import {
  AlertTriangle,
  ArrowRight,
  Check,
  ChevronDown,
  GitCompareArrows,
  Loader2,
  ShieldCheck,
  X,
} from "lucide-react";
import type { ToolActivity } from "../../shared/types";
import type { Preview } from "../view-types";
import { Button } from "./ui/button";

const toolNames: Record<string, string> = {
  read_file: "Read file",
  list_files: "Explore files",
  search_repository: "Search repository",
  web_search: "Search the web",
  fetch_url: "Fetch web page",
  apply_patch: "Edit file",
  execute_command: "Run command",
  run_check: "Run verification check",
  verify_npm_app: "Verify app launch",
  git_diff: "Inspect changes",
};
export default function ToolCard({
  tool,
  onReview,
  onPreview,
}: {
  tool: ToolActivity;
  onReview: (tool: ToolActivity) => void;
  onPreview: (preview: Preview) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const [full, setFull] = useState<ToolActivity | null>(null);
  const sessionId = useStore((s) => s.session?.id);
  // Reopened conversations carry compact tool cards; load the rest on demand.
  async function details(): Promise<ToolActivity> {
    if (!tool.details_omitted || !sessionId) return tool;
    if (full) return full;
    const loaded = await api.rpc<ToolActivity>("session.tool", {
      session_id: sessionId,
      tool_id: tool.id,
    });
    setFull(loaded);
    return loaded;
  }
  const shown = full ?? tool;
  // A check can exit 0 and still not count as verification.
  const notCounted = tool.verification?.status === "not_counted";
  const icon =
    tool.status === "approval" ? (
      <ShieldCheck size={15} />
    ) : tool.status === "running" ? (
      <Loader2 size={15} className="spin" />
    ) : notCounted ? (
      <AlertTriangle size={15} />
    ) : tool.status === "completed" ? (
      <Check size={15} />
    ) : (
      <X size={15} />
    );
  return (
    <div
      className={`tool-card tool-${notCounted ? "unverified" : tool.status}`}
    >
      <button
        className="tool-summary"
        onClick={() => {
          if (!expanded)
            void details().catch((e) => useStore.getState().setError(e));
          setExpanded(!expanded);
        }}
        aria-expanded={expanded}
      >
        <span className="tool-icon">{icon}</span>
        <span className="tool-label">{toolNames[tool.name] || tool.name}</span>
        <code>
          {String(
            tool.arguments.path ||
              tool.arguments.query ||
              tool.arguments.url ||
              tool.arguments.command ||
              "",
          ).slice(0, 75)}
        </code>
        <ChevronDown size={13} className={expanded ? "rotate" : ""} />
      </button>
      {tool.verification && tool.verification.status !== "passed" && (
        <p className="tool-verification" role="note">
          {tool.verification.status === "not_counted"
            ? "Exited successfully but didn’t count as verification. "
            : tool.verification.status === "failed"
              ? "Didn’t pass verification. "
              : ""}
          {tool.verification.reason}
        </p>
      )}
      {expanded && (
        <pre className="tool-detail">
          {shown.output || JSON.stringify(shown.arguments, null, 2)}
        </pre>
      )}
      {tool.status === "approval" && (
        <div className="tool-approval">
          <span>
            {tool.name === "apply_patch"
              ? "A proposed edit is ready for your review."
              : "Permission needed to run on your machine."}
          </span>
          <Button size="sm" onClick={() => onReview(tool)}>
            Review <ArrowRight size={13} />
          </Button>
        </div>
      )}
      {(tool.preview || tool.has_preview) && tool.status !== "approval" && (
        <button
          className="tool-diff-link"
          onClick={() =>
            void details()
              .then((loaded) => loaded.preview && onPreview(loaded.preview))
              .catch((e) => useStore.getState().setError(e))
          }
        >
          <GitCompareArrows size={13} /> View diff <ArrowRight size={12} />
        </button>
      )}
    </div>
  );
}
