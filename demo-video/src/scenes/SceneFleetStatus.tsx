import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import { COLORS, FONTS, SceneShell, TerminalWindow, typeText } from "../theme";

interface FleetRow {
  alias: string;
  plan: string;
  usedPct: number;
  resetWindow: string;
  resets: string;
  credits: string;
  pace: string;
  color: string;
}

const ROWS: FleetRow[] = [
  {
    alias: "personal",
    plan: "pro",
    usedPct: 12,
    resetWindow: "in 5d 14h",
    resets: "2/0",
    credits: "43,320 avail",
    pace: "-8 behind",
    color: COLORS.emeraldBright,
  },
  {
    alias: "work",
    plan: "promax",
    usedPct: 24,
    resetWindow: "in 5d 14h",
    resets: "-",
    credits: "71,210 avail",
    pace: "+4 ahead",
    color: COLORS.cyan,
  },
  {
    alias: "backup",
    plan: "pro",
    usedPct: 4,
    resetWindow: "in 6d 20h",
    resets: "-",
    credits: "61,710 avail",
    pace: "-1 behind",
    color: COLORS.emeraldBright,
  },
];

export const SceneFleetStatus: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const headerOpacity = interpolate(frame, [0, 18], [0, 1], {
    extrapolateRight: "clamp",
  });
  const cmd = typeText("codexctl status", frame, 8, 1.5);
  const showTable = frame > 26;

  return (
    <SceneShell
      stepLabel="01 / Fleet Usage & Statusline"
      accent={COLORS.emeraldBright}
    >
      <div
        style={{
          padding: "112px 72px 56px",
          height: "100%",
          boxSizing: "border-box",
          display: "flex",
          flexDirection: "column",
          gap: 26,
        }}
      >
        <div style={{ opacity: headerOpacity }}>
          <div
            style={{
              fontSize: 50,
              fontWeight: 750,
              letterSpacing: "-0.03em",
              lineHeight: 1.12,
            }}
          >
            Every weekly window, credit pool, and fleet pace in one glance
          </div>
          <div style={{ marginTop: 10, fontSize: 24, color: COLORS.textMuted }}>
            Live{" "}
            <span
              style={{ fontFamily: FONTS.mono, color: COLORS.emeraldBright }}
            >
              --watch
            </span>{" "}
            mode, stable{" "}
            <span style={{ fontFamily: FONTS.mono, color: COLORS.cyan }}>
              --json
            </span>{" "}
            output, and offline prompt integration via{" "}
            <span style={{ fontFamily: FONTS.mono, color: COLORS.amber }}>
              codexctl statusline
            </span>
            .
          </div>
        </div>

        <TerminalWindow title="zsh — codexctl status" style={{ flex: 1 }}>
          <div style={{ fontSize: 23, marginBottom: 20 }}>
            <span style={{ color: COLORS.emeraldBright }}>❯ </span>
            <span style={{ color: COLORS.text }}>{cmd}</span>
            {frame < 28 ? (
              <span
                style={{
                  display: "inline-block",
                  width: 11,
                  height: 24,
                  backgroundColor: COLORS.emeraldBright,
                  marginLeft: 4,
                  verticalAlign: "middle",
                  opacity: Math.floor(frame / 6) % 2 === 0 ? 1 : 0,
                }}
              />
            ) : null}
          </div>

          {showTable ? (
            <div style={{ display: "flex", flexDirection: "column", gap: 14 }}>
              <div
                style={{
                  display: "grid",
                  gridTemplateColumns:
                    "165px 110px 260px 150px 100px 200px 150px",
                  fontSize: 16,
                  color: COLORS.textDim,
                  padding: "0 18px 8px",
                  borderBottom: `1px solid ${COLORS.border}`,
                  textTransform: "uppercase",
                  letterSpacing: "0.08em",
                }}
              >
                <div>Account</div>
                <div>Plan</div>
                <div>Long Used</div>
                <div>Resets In</div>
                <div>Banked</div>
                <div>Credits</div>
                <div>Pace</div>
              </div>

              {ROWS.map((row, idx) => {
                const rowSpring = spring({
                  frame: frame - 30 - idx * 10,
                  fps,
                  config: { damping: 18, stiffness: 130 },
                });
                const barWidth = interpolate(
                  frame,
                  [36 + idx * 10, 68 + idx * 10],
                  [0, row.usedPct],
                  { extrapolateLeft: "clamp", extrapolateRight: "clamp" },
                );
                return (
                  <div
                    key={row.alias}
                    style={{
                      opacity: rowSpring,
                      transform: `translateY(${interpolate(rowSpring, [0, 1], [16, 0])}px)`,
                      display: "grid",
                      gridTemplateColumns:
                        "165px 110px 260px 150px 100px 200px 150px",
                      alignItems: "center",
                      padding: "16px 18px",
                      borderRadius: 12,
                      backgroundColor: COLORS.surface,
                      border: `1px solid ${COLORS.border}`,
                      fontSize: 19,
                    }}
                  >
                    <div style={{ fontWeight: 700, color: COLORS.text }}>
                      {row.alias}
                    </div>
                    <div style={{ color: COLORS.textMuted }}>{row.plan}</div>
                    <div
                      style={{
                        display: "flex",
                        alignItems: "center",
                        gap: 12,
                      }}
                    >
                      <div
                        style={{
                          width: 155,
                          height: 12,
                          borderRadius: 999,
                          backgroundColor: "#192B28",
                          overflow: "hidden",
                        }}
                      >
                        <div
                          style={{
                            width: `${barWidth}%`,
                            height: "100%",
                            borderRadius: 999,
                            backgroundColor: row.color,
                          }}
                        />
                      </div>
                      <span style={{ color: row.color, fontWeight: 700 }}>
                        {Math.round(barWidth)}%
                      </span>
                    </div>
                    <div style={{ color: COLORS.textMuted }}>
                      {row.resetWindow}
                    </div>
                    <div
                      style={{
                        color:
                          row.resets !== "-" ? COLORS.amber : COLORS.textDim,
                        fontWeight: row.resets !== "-" ? 700 : 400,
                      }}
                    >
                      {row.resets}
                    </div>
                    <div style={{ color: COLORS.textMuted }}>{row.credits}</div>
                    <div style={{ color: row.color }}>{row.pace}</div>
                  </div>
                );
              })}

              {/* Fleet footer row */}
              <div
                style={{
                  marginTop: 6,
                  opacity: interpolate(frame, [76, 92], [0, 1], {
                    extrapolateLeft: "clamp",
                    extrapolateRight: "clamp",
                  }),
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "space-between",
                  padding: "14px 20px",
                  borderRadius: 12,
                  backgroundColor: "rgba(16, 185, 129, 0.10)",
                  border: `1px solid ${COLORS.emerald}44`,
                  fontSize: 18,
                }}
              >
                <div>
                  <span
                    style={{ color: COLORS.emeraldBright, fontWeight: 700 }}
                  >
                    Fleet Pace: -2 behind
                  </span>{" "}
                  <span style={{ color: COLORS.textMuted }}>
                    · 3/3 server accounts healthy · 2 banked resets available
                  </span>
                </div>
                <div style={{ color: COLORS.cyan }}>
                  statusline: work 24% wk · 5d14h
                </div>
              </div>

              <div
                style={{
                  opacity: interpolate(frame, [92, 108], [0, 1], {
                    extrapolateLeft: "clamp",
                    extrapolateRight: "clamp",
                  }),
                  display: "flex",
                  gap: 16,
                  fontSize: 16,
                  color: COLORS.textMuted,
                  paddingTop: 6,
                }}
              >
                <div
                  style={{
                    flex: 1,
                    padding: "12px 16px",
                    borderRadius: 10,
                    backgroundColor: COLORS.surface,
                    border: `1px solid ${COLORS.border}`,
                  }}
                >
                  <span style={{ color: COLORS.emeraldBright }}>✔ </span>
                  codexctl doctor · codex-cli 0.173.0 · account server OK
                </div>
                <div
                  style={{
                    padding: "12px 16px",
                    borderRadius: 10,
                    backgroundColor: COLORS.surface,
                    border: `1px solid ${COLORS.border}`,
                  }}
                >
                  <span style={{ color: COLORS.amber }}>❯ </span>
                  codexctl status --watch
                </div>
              </div>
            </div>
          ) : null}
        </TerminalWindow>
      </div>
    </SceneShell>
  );
};
