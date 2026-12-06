import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import { COLORS, FONTS, SceneShell, TerminalWindow, typeText } from "../theme";

export const SceneResetsGuards: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const cmd = typeText("codexctl resets --redeem work", frame, 8, 1.7);
  const resetProgress = interpolate(frame, [52, 82], [100, 0], {
    extrapolateLeft: "clamp",
    extrapolateRight: "clamp",
  });

  const shields = [
    {
      title: "Separate Approval Flags",
      detail:
        "--allow-billing never implies --allow-resets. Both fail closed in non-interactive shells.",
      accent: COLORS.amber,
    },
    {
      title: "No Silent Credit Bills",
      detail:
        "Recovery never auto-selects usage-based accounts. Explicit --account never redeems resets.",
      accent: COLORS.emeraldBright,
    },
    {
      title: "Composite Identity Guard",
      detail:
        "Matches workspace and login claims together; refuses to overwrite stored credentials on conflict.",
      accent: COLORS.cyan,
    },
  ];

  return (
    <SceneShell
      stepLabel="03 / Banked Resets & Safety Shields"
      accent={COLORS.amber}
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
            Redeem banked resets on time. Never bill credits by accident.
          </div>
          <div style={{ marginTop: 10, fontSize: 24, color: COLORS.textMuted }}>
            Spends the qualifying banked reset closest to expiry—and only after
            a window is genuinely exhausted.
          </div>
        </div>

        <div style={{ display: "flex", gap: 32, flex: 1 }}>
          {/* Left terminal */}
          <TerminalWindow title="zsh — codexctl resets" style={{ flex: 1.12 }}>
            <div style={{ fontSize: 21, marginBottom: 18 }}>
              <span style={{ color: COLORS.amber }}>❯ </span>
              <span style={{ color: COLORS.text }}>{cmd}</span>
            </div>

            <div
              style={{
                opacity: interpolate(frame, [28, 38], [0, 1], {
                  extrapolateLeft: "clamp",
                  extrapolateRight: "clamp",
                }),
                display: "flex",
                flexDirection: "column",
                gap: 16,
              }}
            >
              <div
                style={{
                  padding: "16px 18px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  fontSize: 17,
                  lineHeight: 1.6,
                }}
              >
                <div style={{ color: COLORS.textMuted }}>
                  Account: <strong style={{ color: COLORS.text }}>work</strong>{" "}
                  (exhausted weekly window)
                </div>
                <div style={{ color: COLORS.amber }}>
                  Selected credit: soonest-expiring banked reset (expires in
                  18h)
                </div>
              </div>

              {/* Animated gauge dropping 100% -> 0% */}
              <div
                style={{
                  padding: "18px 20px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${resetProgress < 20 ? COLORS.emerald : COLORS.rose}55`,
                }}
              >
                <div
                  style={{
                    display: "flex",
                    justifyContent: "space-between",
                    fontSize: 18,
                    marginBottom: 10,
                  }}
                >
                  <span style={{ color: COLORS.textMuted }}>
                    work · Weekly Window Usage
                  </span>
                  <span
                    style={{
                      fontWeight: 700,
                      color:
                        resetProgress < 20 ? COLORS.emeraldBright : COLORS.rose,
                    }}
                  >
                    {Math.round(resetProgress)}%
                  </span>
                </div>
                <div
                  style={{
                    height: 16,
                    borderRadius: 999,
                    backgroundColor: "#192B28",
                    overflow: "hidden",
                  }}
                >
                  <div
                    style={{
                      width: `${resetProgress}%`,
                      height: "100%",
                      borderRadius: 999,
                      backgroundColor:
                        resetProgress < 20 ? COLORS.emeraldBright : COLORS.rose,
                    }}
                  />
                </div>
              </div>

              <div
                style={{
                  opacity: interpolate(frame, [84, 98], [0, 1], {
                    extrapolateLeft: "clamp",
                    extrapolateRight: "clamp",
                  }),
                  padding: "14px 18px",
                  borderRadius: 12,
                  backgroundColor: COLORS.emeraldSoft,
                  border: `1px solid ${COLORS.emerald}55`,
                  color: COLORS.emeraldBright,
                  fontSize: 18,
                  fontWeight: 600,
                }}
              >
                ✔ Redeemed 1 banked reset on work · Fresh window ready (1 left)
              </div>

              <div
                style={{
                  opacity: interpolate(frame, [96, 110], [0, 1], {
                    extrapolateLeft: "clamp",
                    extrapolateRight: "clamp",
                  }),
                  padding: "14px 18px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  fontSize: 16,
                  color: COLORS.textMuted,
                  display: "flex",
                  justifyContent: "space-between",
                }}
              >
                <span>
                  <span style={{ color: COLORS.amber }}>❯ </span>
                  codexctl resets --claim
                </span>
                <span style={{ color: COLORS.cyan }}>
                  auto-claims expiring resets
                </span>
              </div>
            </div>
          </TerminalWindow>

          {/* Right safety cards */}
          <div
            style={{
              flex: 0.9,
              display: "flex",
              flexDirection: "column",
              justifyContent: "space-between",
              gap: 18,
            }}
          >
            {shields.map((card, idx) => {
              const s = spring({
                frame: frame - 26 - idx * 14,
                fps,
                config: { damping: 18, stiffness: 130 },
              });
              return (
                <div
                  key={card.title}
                  style={{
                    flex: 1,
                    opacity: s,
                    transform: `translateY(${interpolate(s, [0, 1], [18, 0])}px)`,
                    backgroundColor: COLORS.bgElevated,
                    border: `1px solid ${card.accent}44`,
                    borderRadius: 16,
                    padding: "22px 24px",
                    display: "flex",
                    flexDirection: "column",
                    justifyContent: "center",
                    gap: 8,
                  }}
                >
                  <div
                    style={{
                      fontFamily: FONTS.mono,
                      fontSize: 20,
                      fontWeight: 700,
                      color: card.accent,
                    }}
                  >
                    {card.title}
                  </div>
                  <div
                    style={{
                      fontSize: 18,
                      lineHeight: 1.45,
                      color: COLORS.textMuted,
                    }}
                  >
                    {card.detail}
                  </div>
                </div>
              );
            })}
          </div>
        </div>
      </div>
    </SceneShell>
  );
};
