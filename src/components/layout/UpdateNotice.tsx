// 顶部更新提示条：有新版时贴在页面内容上方。
//
// 刻意做成一条安静的行而不是弹窗：用户可能正看着请求列表，盖上来一个模态框
// 只会被当成广告。它只回答两件事 —— 「有新版本」和「点一下就装好」。
//
// 一旦开始更新，这条就变成进度 / 「正在重启」，因为装完进程会自己退出重启，
// 用户得知道刚才那一下不是卡死了。

import { openUrl } from "@tauri-apps/plugin-opener";
import { ArrowUpCircle, ChevronDown, ExternalLink, X } from "lucide-react";
import { useState } from "react";

import { Button } from "@/components/ui/button";
import { cancelUpdate, percent, startUpdate, updating, useUpdater } from "@/lib/updater";
import { cn } from "@/lib/utils";

/** 用户点过「稍后」的那一版。换版本（或重启）之后会重新提示。 */
const DISMISS_KEY = "apilot.update.dismissed";

function dismissedVersion(): string | null {
  try {
    return localStorage.getItem(DISMISS_KEY);
  } catch {
    return null;
  }
}

function mb(bytes: number): string {
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

export function UpdateNotice() {
  const { available, phase } = useUpdater();
  const [skipped, setSkipped] = useState<string | null>(dismissedVersion);
  // 更新内容默认收着：这一条的本分是「安静地提示」，想看的人点一下再展开。
  const [expanded, setExpanded] = useState(false);

  if (!available) return null;
  const busy = updating(phase);
  if (!busy && skipped === available.version) return null;

  const skip = () => {
    setSkipped(available.version);
    try {
      localStorage.setItem(DISMISS_KEY, available.version);
    } catch {
      /* 存不下就只是这次运行里不再提示 */
    }
  };

  const pct = percent(phase);
  const hasNotes = available.notes.trim().length > 0;
  const showNotes = hasNotes && expanded && !busy;

  return (
    <div className="shrink-0 px-6 pt-3">
      <div className="bg-card rounded-lg border text-xs">
        <div className="flex items-center gap-2.5 px-3 py-2">
          <ArrowUpCircle
            className={cn(
              "size-3.5 shrink-0",
              busy ? "text-blue-500" : "text-orange-500",
            )}
          />
          {busy ? (
            <>
              <span className="shrink-0">
                {phase.kind === "downloading"
                  ? `正在下载 Apilot ${available.version}…`
                  : phase.kind === "installing"
                    ? "正在安装…"
                    : "正在重启…"}
              </span>
              <span className="bg-muted h-1 min-w-24 flex-1 overflow-hidden rounded-full">
                <span
                  className={cn(
                    "bg-primary block h-full",
                    pct === null
                      ? "w-1/3 animate-pulse"
                      : "transition-[width] duration-200",
                  )}
                  style={pct === null ? undefined : { width: `${pct}%` }}
                />
              </span>
              <span className="text-muted-foreground shrink-0 tabular-nums">
                {phase.kind === "downloading"
                  ? phase.total
                    ? `${pct}% · ${mb(phase.done)} / ${mb(phase.total)}`
                    : mb(phase.done)
                  : phase.kind === "installing"
                    ? "稍等片刻"
                    : "装完会自动重开"}
              </span>
              {phase.kind === "downloading" && (
                <Button size="sm" variant="ghost" onClick={() => void cancelUpdate()}>
                  取消
                </Button>
              )}
            </>
          ) : (
            <>
              <span className="min-w-0 truncate">
                发现新版本 <span className="font-mono">{available.version}</span>
                {available.asset_size > 0 && (
                  <span className="text-muted-foreground">
                    （{mb(available.asset_size)}）
                  </span>
                )}
              </span>
              <span className="ml-auto flex shrink-0 items-center gap-1">
                {hasNotes ? (
                  <Button
                    size="sm"
                    variant="ghost"
                    aria-expanded={expanded}
                    onClick={() => setExpanded((v) => !v)}
                  >
                    更新内容
                    <ChevronDown
                      className={cn(
                        "size-3 transition-transform duration-150",
                        expanded && "rotate-180",
                      )}
                    />
                  </Button>
                ) : (
                  // 没有说明的版本（这套约定之前发的）只能去 Release 页面看。
                  <Button
                    size="sm"
                    variant="ghost"
                    title="在 Release 页面查看"
                    onClick={() => void openUrl(available.html_url).catch(() => {})}
                  >
                    <ExternalLink className="size-3" />
                  </Button>
                )}
                <Button size="sm" onClick={() => void startUpdate()}>
                  立即更新
                </Button>
                <Button size="sm" variant="ghost" title="稍后" onClick={skip}>
                  <X className="size-3" />
                </Button>
              </span>
            </>
          )}
        </div>
        {showNotes && (
          <div className="max-h-60 overflow-y-auto border-t px-3 py-2.5">
            <pre className="font-sans text-xs leading-relaxed whitespace-pre-wrap">
              {available.notes}
            </pre>
          </div>
        )}
      </div>
    </div>
  );
}
