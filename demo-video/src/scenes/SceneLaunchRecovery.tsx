import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import {
  Badge,
  COLORS,
  FONTS,
  SceneShell,
  TerminalWindow,
  typeText,
} from "../theme";

export const SceneLaunchRecovery: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const cmd = typeText(
    'codexctl codex -- "implement the parser"',
    frame,
    8,
    1.9,
  );
  const relayPulse = interpolate(frame % 30, [0, 15, 30], [0.55, 1, 0.55], {
    extrapolateRight: "clamp",
  });

  const events = [
    {
      at: 30,
      text: "✔ Selected least-loaded included account: backup (4% wk)",
      color: COLORS.emeraldBright,
    },
    {
      at: 48,
      text: "⚡ Loopback relay listening on 127.0.0.1:49210 (SSE classifier)",
      color: COLORS.cyan,
    },
    {
      at: 70,
      text: "⚠ HTTP 429 / workspace spend cap classified on backup",
      color: COLORS.rose,
    },
    {
      at: 90,
      text: "↻ Rotating session to personal (12% wk · usage-based skipped)",
      color: COLORS.amber,
    },
    {
      at: 112,
      text: "✔ Resumed cleanly on personal — zero prompt or diff lost",
      color: COLORS.emeraldBright,
    },
  ];

  return (
    <SceneShell
      stepLabel="02 / Load-Balanced Launch & Relay"
      accent={COLORS.cyan}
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
        <div>
          <div
            style={{
              fontSize: 50,
              fontWeight: 750,
              letterSpacing: "-0.03em",
              lineHeight: 1.12,
            }}
          >
            Spread launches across accounts. Recover past 429s automatically.
          </div>
          <div style={{ marginTop: 10, fontSize: 24, color: COLORS.textMuted }}>
            Prompts, source code, and tool execution stay local; Codex sends
            inference traffic straight to OpenAI.
          </div>
        </div>

        <div style={{ display: "flex", gap: 32, flex: 1 }}>
          {/* Left terminal */}
          <TerminalWindow
            title="zsh — codexctl codex (auto recovery)"
            style={{ flex: 1.2 }}
          >
            <div style={{ fontSize: 21, marginBottom: 20 }}>
              <span style={{ color: COLORS.emeraldBright }}>❯ </span>
              <span style={{ color: COLORS.text }}>{cmd}</span>
            </div>

            <div style={{ display: "flex", flexDirection: "column", gap: 15 }}>
              {events.map((ev) => {
                const s = spring({
                  frame: frame - ev.at,
                  fps,
                  config: { damping: 18, stiffness: 130 },
                });
                return (
                  <div
                    key={ev.text}
                    style={{
                      opacity: s,
                      transform: `translateX(${interpolate(s, [0, 1], [-18, 0])}px)`,
                      fontSize: 18,
                      lineHeight: 1.45,
                      color: ev.color,
                      padding: "11px 14px",
                      borderRadius: 10,
                      backgroundColor: COLORS.surface,
                      border: `1px solid ${ev.color}33`,
                    }}
                  >
                    {ev.text}
                  </div>
                );
              })}
            </div>
          </TerminalWindow>

          {/* Right flow + Codex >= 0.171 card */}
          <div
            style={{
              flex: 0.85,
              display: "flex",
              flexDirection: "column",
              gap: 20,
            }}
          >
            <div
              style={{
                flex: 1,
                backgroundColor: COLORS.bgElevated,
                border: `1px solid ${COLORS.borderBright}`,
                borderRadius: 18,
                padding: 26,
                display: "flex",
                flexDirection: "column",
                justifyContent: "space-between",
                gap: 14,
              }}
            >
              <div
                style={{
                  fontFamily: FONTS.mono,
                  fontSize: 16,
                  color: COLORS.cyan,
                  letterSpacing: "0.08em",
                  textTransform: "uppercase",
                }}
              >
                Direct Data Path
              </div>

              {[
                {
                  title: "Codex CLI Lane",
                  sub: "Pinned --account or auto-selected",
                  accent: COLORS.emeraldBright,
                },
                {
                  title: "Loopback HTTP/SSE Relay",
                  sub: "Classifies 429s & spend caps locally",
                  accent: COLORS.cyan,
                },
                {
                  title: "OpenAI Responses API",
                  sub: "Direct inference · code never touches server",
                  accent: COLORS.violet,
                },
              ].map((node, i) => (
                <div
                  key={node.title}
                  style={{
                    padding: "14px 16px",
                    borderRadius: 12,
                    backgroundColor: COLORS.surface,
                    border: `1px solid ${node.accent}${i === 1 ? "88" : "44"}`,
                    boxShadow:
                      i === 1
                        ? `0 0 24px rgba(56, 189, 248, ${0.18 * relayPulse})`
                        : "none",
                  }}
                >
                  <div
                    style={{
                      fontSize: 20,
                      fontWeight: 700,
                      color: node.accent,
                    }}
                  >
                    {node.title}
                  </div>
                  <div
                    style={{
                      fontSize: 16,
                      color: COLORS.textMuted,
                      marginTop: 4,
                    }}
                  >
                    {node.sub}
                  </div>
                </div>
              ))}
            </div>

            <div
              style={{
                backgroundColor: COLORS.bgElevated,
                border: `1px solid ${COLORS.borderBright}`,
                borderRadius: 18,
                padding: "22px 26px",
                display: "flex",
                flexDirection: "column",
                gap: 10,
              }}
            >
              <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
                <Badge
                  label="Codex >= 0.171"
                  color={COLORS.amber}
                  bg={COLORS.amberSoft}
                  style={{ fontSize: 15, padding: "5px 12px" }}
                />
                <span style={{ fontSize: 18, fontWeight: 700 }}>
                  Smart resume vs fork
                </span>
              </div>
              <div
                style={{
                  fontSize: 16,
                  lineHeight: 1.45,
                  color: COLORS.textMuted,
                }}
              >
                Detects provider mismatches before launch and prints the exact{" "}
                <span style={{ fontFamily: FONTS.mono, color: COLORS.text }}>
                  codexctl codex --account work fork &lt;ID&gt;
                </span>{" "}
                command.
              </div>
            </div>
          </div>
        </div>
      </div>
    </SceneShell>
  );
};
