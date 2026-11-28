import { useCallback, useEffect, useState } from "react";
import { FolderOpen, RotateCw } from "lucide-react";
import type { ImageSet } from "./api";
import { listSets } from "./api";
import CurationGrid from "./components/CurationGrid";

/** Bow's page: pick an image set George downloaded, then review it in the grid
 * (delete the misses, cull duplicates, open the folder). Searching and
 * downloading happen in George. */
export default function App() {
  const [sets, setSets] = useState<ImageSet[]>([]);
  const [chosen, setChosen] = useState("");

  const refreshSets = useCallback(async () => {
    const next = await listSets();
    setSets(next);
    setChosen((cur) => (cur && next.some((s) => s.path === cur) ? cur : next.length ? next[0].path : ""));
  }, []);

  // State is set from the promise callback, never synchronously in the effect
  // (react-hooks/set-state-in-effect).
  useEffect(() => { Promise.resolve().then(refreshSets); }, [refreshSets]);

  const current = sets.find((s) => s.path === chosen);

  return (
    <div
      style={{
        display: "grid",
        gridTemplateColumns: "260px 1fr",
        height: "100vh",
        width: "100vw",
        overflow: "hidden",
        background: "var(--surface-forge-base)",
        color: "var(--text-forge-body)",
        fontFamily: "var(--font-body)",
      }}
    >
      {/* SIDEBAR: the image sets */}
      <aside style={{ background: "var(--surface-forge-side)", borderRight: "1px solid var(--border-forge)", display: "flex", flexDirection: "column", minHeight: 0 }}>
        <div style={{ padding: "20px 18px 12px", display: "flex", alignItems: "center", gap: 11 }}>
          <img src="./emblem.png" alt="Agent 008" style={{ height: 44 }} />
          <div style={{ lineHeight: 1.1 }}>
            <div style={{ fontFamily: "var(--font-display)", color: "var(--gold-500)", fontSize: 21, whiteSpace: "nowrap" }}>Agent 008</div>
            <div style={{ fontFamily: "var(--font-type)", color: "var(--text-forge-mute)", fontSize: 9.5, letterSpacing: ".16em", marginTop: 5, whiteSpace: "nowrap" }}>THE LINEUP</div>
          </div>
        </div>
        <div style={{ height: 1, background: "var(--rule-gold)", opacity: 0.5, margin: "4px 14px 8px" }} />

        <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", padding: "8px 20px 4px" }}>
          <span style={navGroupLabel}>IMAGE SETS</span>
          <button onClick={refreshSets} title="Refresh the list" style={iconButton}><RotateCw size={13} /></button>
        </div>
        <div style={{ overflow: "auto", minHeight: 0, flex: 1 }}>
          {sets.length === 0 && (
            <div style={{ padding: "8px 20px", fontFamily: "var(--font-type)", fontSize: 11, color: "var(--text-forge-mute)" }}>
              No image sets yet. Ask George to collect some pictures.
            </div>
          )}
          {sets.map((s) => {
            const active = s.path === chosen;
            return (
              <div
                key={s.path}
                role="button"
                tabIndex={0}
                onClick={() => setChosen(s.path)}
                onKeyDown={(e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); setChosen(s.path); } }}
                style={active ? navItemActive : navItemInactive}
                title={s.path}
              >
                <FolderOpen size={16} />
                <span style={{ flex: 1, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>{s.name.replace(/_/g, " ")}</span>
                <span style={{ fontSize: 10, opacity: 0.8 }}>{s.count}</span>
              </div>
            );
          })}
        </div>
      </aside>

      {/* MAIN: the grid for the chosen set */}
      <div style={{
        position: "relative",
        backgroundColor: "var(--surface-forge-base)",
        backgroundImage: "linear-gradient(180deg, rgba(10,10,11,.72), rgba(10,10,11,.88)), url('./bg_embers.png')",
        backgroundSize: "cover", backgroundPosition: "center",
        display: "flex", flexDirection: "column", overflow: "hidden",
      }}>
        <div style={{ padding: "18px 26px 14px", background: "var(--surface-forge-head)", borderBottom: "1px solid var(--border-forge)" }}>
          <div style={{ fontFamily: "var(--font-type)", fontSize: 10, letterSpacing: ".2em", textTransform: "uppercase", color: "var(--ember-400)" }}>
            Pick the keepers
          </div>
          <h2 style={{ fontFamily: "var(--font-display)", color: "var(--gold-500)", fontSize: 34, lineHeight: 1, margin: "3px 0 0", fontWeight: 400 }}>
            {current ? current.name.replace(/_/g, " ") : "The Lineup"}
          </h2>
        </div>
        <div style={{ flex: 1, overflow: "hidden", padding: "18px 26px 22px", display: "flex", minHeight: 0 }}>
          {chosen && <CurationGrid key={chosen} baseDir={chosen} />}
        </div>
      </div>
    </div>
  );
}

const navGroupLabel: React.CSSProperties = {
  fontFamily: "var(--font-type)", fontSize: 9.5, letterSpacing: ".2em", color: "var(--text-forge-faint)",
};
const iconButton: React.CSSProperties = {
  background: "transparent", border: "none", color: "var(--text-forge-mute)", cursor: "pointer", display: "flex", padding: 3,
};
const navItemBase: React.CSSProperties = {
  display: "flex", alignItems: "center", gap: 10, height: 40, padding: "0 20px", cursor: "pointer",
  fontFamily: "var(--font-type)", fontSize: 12, letterSpacing: ".04em", borderLeft: "3px solid transparent",
};
const navItemActive: React.CSSProperties = { ...navItemBase, background: "var(--surface-forge-lit)", color: "var(--gold-400)", borderLeft: "3px solid var(--gold-500)" };
const navItemInactive: React.CSSProperties = { ...navItemBase, color: "var(--text-forge-mute)" };
