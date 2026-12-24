// 应用自更新的前端状态：顶部提示条与设置页的「应用更新」共用同一份。
//
// 为什么抽成一个模块级 store：更新是**全局**的一件事（进度只有一个、同一时刻
// 只允许一次下载），两处各订阅一遍进度事件必然走样 —— 顶部条在下载，设置页
// 却显示「空闲」，点下去还会报「上一次更新还没结束」。所以状态放这里，两处只读。
//
// 查、下、校验、装全在后端（`src-tauri/src/update/`）。这里只负责订阅事件、
// 把一键更新串起来，别的什么都不做。

import { listen } from "@tauri-apps/api/event";
import { useSyncExternalStore } from "react";

import { api, type ReleaseInfo, type UpdateProgress } from "@/lib/api";

/** 下载进度事件。与 `src-tauri/src/commands/update.rs` 的常量必须一致。 */
export const UPDATE_PROGRESS = "apilot://update-progress";
/** 「发现新版本」事件（启动后自动检查时发出）。 */
export const UPDATE_AVAILABLE = "apilot://update-available";

/** 更新进行到哪一步。 */
export type UpdatePhase =
  | { kind: "idle" }
  | { kind: "downloading"; done: number; total: number | null }
  /** 下载完了，正在交给系统装（macOS / Windows 上这一步很快）。 */
  | { kind: "installing" }
  /** 等本进程退出、由安装脚本拉起新版。界面只剩一句「正在重启」。 */
  | { kind: "restarting" };

export interface UpdaterSnapshot {
  /** 查到的新版本；null = 没有可提示的版本。 */
  available: ReleaseInfo | null;
  phase: UpdatePhase;
}

const IDLE: UpdatePhase = { kind: "idle" };

let snapshot: UpdaterSnapshot = { available: null, phase: IDLE };
const watchers = new Set<() => void>();

function set(patch: Partial<UpdaterSnapshot>) {
  snapshot = { ...snapshot, ...patch };
  for (const w of watchers) w();
}

function subscribe(fn: () => void): () => void {
  watchers.add(fn);
  return () => {
    watchers.delete(fn);
  };
}

/** 组件里用：拿到实时状态。 */
export function useUpdater(): UpdaterSnapshot {
  return useSyncExternalStore(subscribe, () => snapshot);
}

let started = false;

/** 应用启动时订阅一次（见 `App.tsx`）。重复调用无害。 */
export function initUpdater(): void {
  if (started) return;
  started = true;
  listen<ReleaseInfo>(UPDATE_AVAILABLE, ({ payload }) => set({ available: payload })).catch(
    () => {
      /* 浏览器（非 Tauri）环境下静默失败 */
    },
  );
  listen<UpdateProgress>(UPDATE_PROGRESS, ({ payload }) => {
    if (payload.phase === "downloading") {
      set({
        phase: {
          kind: "downloading",
          done: payload.downloaded ?? 0,
          total: payload.total ?? null,
        },
      });
    } else if (payload.phase === "installing") {
      set({ phase: { kind: "installing" } });
    } else {
      set({ phase: { kind: "restarting" } });
    }
  }).catch(() => {});
}

/** 正在更新（下载 / 安装 / 重启），这期间所有更新入口都该锁住。 */
export function updating(phase: UpdatePhase): boolean {
  return phase.kind !== "idle";
}

/** 进度百分比；总长未知时返回 `null`（画成不确定的进度条）。 */
export function percent(phase: UpdatePhase): number | null {
  if (phase.kind !== "downloading" || !phase.total) return null;
  return Math.min(100, Math.round((phase.done / phase.total) * 100));
}

/** 手动检查的结果：`ok: false` 表示这次请求失败了（错误已由 `call` 弹过 toast）。 */
export type CheckOutcome =
  | { ok: true; release: ReleaseInfo | null }
  | { ok: false };

/**
 * 手动检查一次。
 *
 * 与「启动时自动检查」共用同一条命令 —— 两条路的判定完全一样，区别只在
 * 自动那条把错误吞掉（用户没在检查更新，不该看到报错）。
 */
export async function checkNow(): Promise<CheckOutcome> {
  try {
    const result = await api.checkUpdate();
    const release = result.has_update ? result.release : null;
    set({ available: release });
    return { ok: true, release };
  } catch {
    // 已经 toast 过；顺手把上次残留的提示条收掉，免得它继续指着一个查不到的版本。
    set({ available: null });
    return { ok: false };
  }
}

/**
 * 一键更新。**正常情况下不会返回** —— 后端装完就让进程退出、拉起新版；
 * 只有失败才走到 catch。
 */
export async function startUpdate(): Promise<void> {
  if (updating(snapshot.phase)) return;
  set({ phase: { kind: "downloading", done: 0, total: null } });
  try {
    await api.applyUpdate();
  } catch {
    // `call` 已经弹过错误提示；回到空闲，让用户能重试。
    set({ phase: IDLE });
  }
}

export async function cancelUpdate(): Promise<void> {
  try {
    await api.cancelUpdateDownload();
  } catch {
    /* 没有下载在跑 */
  }
  set({ phase: IDLE });
}
