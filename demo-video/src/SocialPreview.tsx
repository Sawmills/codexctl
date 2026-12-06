import React from "react";
import { AbsoluteFill } from "remotion";
import { Badge, COLORS, FONTS } from "./theme";

export const SocialPreview: React.FC = () => {
  return (
    <AbsoluteFill
      style={{
        backgroundColor: COLORS.bg,
        fontFamily: FONTS.sans,
        color: COLORS.text,
        padding: "54px 64px",
        display: "flex",
        flexDirection: "row",
        alignItems: "center",
        justifyContent: "space-between",
        gap: 44,
        overflow: "hidden",
      }}
    >
      <div
        style={{
          position: "absolute",
          inset: 0,
          backgroundImage:
            "radial-gradient(rgba(148, 163, 184, 0.14) 1px, transparent 1px)",
          backgroundSize: "26px 26px",
          opacity: 0.55,
        }}
      />
      <div
        style={{
          position: "absolute",
          top: -180,
          left: -120,
          width: 560,
          height: 560,
          borderRadius: "50%",
          background: `radial-gradient(circle, ${COLORS.emerald}2C 0%, transparent 70%)`,
          filter: "blur(24px)",
        }}
      />
      <div
        style={{
          position: "absolute",
          bottom: -200,
          right: -120,
          width: 560,
          height: 560,
          borderRadius: "50%",
          background: `radial-gradient(circle, ${COLORS.cyan}26 0%, transparent 70%)`,
          filter: "blur(26px)",
        }}
      />

      {/* Left copy */}
      <div
        style={{
          position: "relative",
          zIndex: 2,
          flex: 1.08,
          display: "flex",
          flexDirection: "column",
          gap: 18,
        }}
      >
        <div style={{ display: "flex", alignItems: "center", gap: 12 }}>
          <Badge
            label="Sawmills / Open Source"
            color={COLORS.emeraldBright}
            bg={COLORS.emeraldSoft}
            style={{ fontSize: 15, padding: "6px 14px" }}
          />
          <Badge
            label="Rust 2024 · Apache-2.0"
            color={COLORS.cyan}
            bg={COLORS.cyanSoft}
            style={{ fontSize: 15, padding: "6px 14px" }}
          />
        </div>

        <div
          style={{
            fontSize: 78,
            fontWeight: 800,
            letterSpacing: "-0.045em",
            lineHeight: 1.0,
            background: `linear-gradient(120deg, ${COLORS.text} 15%, ${COLORS.emeraldBright} 62%, ${COLORS.cyan} 100%)`,
            WebkitBackgroundClip: "text",
            WebkitTextFillColor: "transparent",
          }}
        >
          codexctl
        </div>

        <div
          style={{
            fontSize: 25,
            lineHeight: 1.38,
            color: COLORS.textMuted,
            maxWidth: 560,
          }}
        >
          Multi-account manager, fleet usage monitor, and automatic recovery
          launcher for OpenAI Codex CLI &amp; Desktop App.
        </div>

        <div
          style={{
            display: "flex",
            flexWrap: "wrap",
            gap: 10,
            marginTop: 6,
          }}
        >
          {[
            "Fleet Pace & Statusline",
            "429 & Spend-Cap Recovery",
            "Banked Resets",
            "PostgreSQL HA & app-auth",
          ].map((item) => (
            <span
              key={item}
              style={{
                fontFamily: FONTS.mono,
                fontSize: 14,
                color: COLORS.text,
                padding: "6px 12px",
                borderRadius: 10,
                backgroundColor: COLORS.surface,
                border: `1px solid ${COLORS.borderBright}`,
              }}
            >
              {item}
            </span>
          ))}
        </div>
      </div>

      {/* Right mini terminal */}
      <div
        style={{
          position: "relative",
          zIndex: 2,
          flex: 0.96,
          backgroundColor: COLORS.bgElevated,
          border: `1px solid ${COLORS.borderBright}`,
          borderRadius: 18,
          boxShadow: "0 24px 60px rgba(0,0,0,0.6)",
          overflow: "hidden",
        }}
      >
        <div
          style={{
            height: 38,
            backgroundColor: "#111F1D",
            borderBottom: `1px solid ${COLORS.border}`,
            display: "flex",
            alignItems: "center",
            padding: "0 14px",
            gap: 8,
          }}
        >
          <span
            style={{
              width: 10,
              height: 10,
              borderRadius: "50%",
              backgroundColor: "#FF5F56",
            }}
          />
          <span
            style={{
              width: 10,
              height: 10,
              borderRadius: "50%",
              backgroundColor: "#FFBD2E",
            }}
          />
          <span
            style={{
              width: 10,
              height: 10,
              borderRadius: "50%",
              backgroundColor: "#27C93F",
            }}
          />
          <span
            style={{
              marginLeft: 10,
              fontFamily: FONTS.mono,
              fontSize: 13,
              color: COLORS.textMuted,
            }}
          >
            codexctl status
          </span>
        </div>

        <div
          style={{
            padding: "20px 22px",
            fontFamily: FONTS.mono,
            display: "flex",
            flexDirection: "column",
            gap: 14,
          }}
        >
          <div style={{ fontSize: 16 }}>
            <span style={{ color: COLORS.emeraldBright }}>❯ </span>
            <span style={{ color: COLORS.text }}>codexctl status</span>
          </div>

          {[
            {
              alias: "personal",
              plan: "pro",
              pct: 12,
              resets: "2/0",
              pace: "-8 behind",
              color: COLORS.emeraldBright,
            },
            {
              alias: "work",
              plan: "promax",
              pct: 24,
              resets: "-",
              pace: "+4 ahead",
              color: COLORS.cyan,
            },
            {
              alias: "backup",
              plan: "pro",
              pct: 4,
              resets: "-",
              pace: "-1 behind",
              color: COLORS.emeraldBright,
            },
          ].map((row) => (
            <div
              key={row.alias}
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 6,
                padding: "10px 12px",
                borderRadius: 10,
                backgroundColor: COLORS.surface,
                border: `1px solid ${COLORS.border}`,
              }}
            >
              <div
                style={{
                  display: "flex",
                  justifyContent: "space-between",
                  fontSize: 14,
                }}
              >
                <span>
                  <strong style={{ color: COLORS.text }}>{row.alias}</strong>{" "}
                  <span style={{ color: COLORS.textDim }}>{row.plan}</span>
                </span>
                <span style={{ color: row.color }}>
                  {row.pct}% wk · {row.pace}
                </span>
              </div>
              <div
                style={{
                  height: 8,
                  borderRadius: 99,
                  backgroundColor: "#192A27",
                  overflow: "hidden",
                }}
              >
                <div
                  style={{
                    width: `${row.pct}%`,
                    height: "100%",
                    borderRadius: 99,
                    backgroundColor: row.color,
                  }}
                />
              </div>
              <div
                style={{
                  display: "flex",
                  justifyContent: "space-between",
                  fontSize: 12,
                  color: COLORS.textDim,
                }}
              >
                <span>resets: {row.resets}</span>
                <span>mode: account server</span>
              </div>
            </div>
          ))}

          <div
            style={{
              fontSize: 13,
              color: COLORS.emeraldBright,
              padding: "8px 12px",
              borderRadius: 8,
              backgroundColor: COLORS.emeraldSoft,
              border: `1px solid ${COLORS.emerald}44`,
            }}
          >
            ✔ brew install Sawmills/tap/codexctl
          </div>
        </div>
      </div>
    </AbsoluteFill>
  );
};
