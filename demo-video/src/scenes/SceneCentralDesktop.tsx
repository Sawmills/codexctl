import React from "react";
import { interpolate, spring, useCurrentFrame, useVideoConfig } from "remotion";
import { Badge, COLORS, FONTS, SceneShell } from "../theme";

export const SceneCentralDesktop: React.FC = () => {
  const frame = useCurrentFrame();
  const { fps } = useVideoConfig();

  const leftSpring = spring({
    frame: frame - 10,
    fps,
    config: { damping: 18, stiffness: 120 },
  });
  const rightSpring = spring({
    frame: frame - 24,
    fps,
    config: { damping: 18, stiffness: 120 },
  });

  return (
    <SceneShell
      stepLabel="04 / Account Server HA & Desktop App"
      accent={COLORS.violet}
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
            One refresh owner across laptops, CI, and Codex Desktop
          </div>
          <div style={{ marginTop: 10, fontSize: 24, color: COLORS.textMuted }}>
            Scale from local profiles to a PostgreSQL HA account server with
            teammate lending and macOS Desktop{" "}
            <span
              style={{ fontFamily: FONTS.mono, color: COLORS.emeraldBright }}
            >
              app-auth
            </span>
            .
          </div>
        </div>

        <div style={{ display: "flex", gap: 32, flex: 1 }}>
          {/* Left card: codexctl-central */}
          <div
            style={{
              flex: 1,
              opacity: leftSpring,
              transform: `translateY(${interpolate(leftSpring, [0, 1], [22, 0])}px)`,
              backgroundColor: COLORS.bgElevated,
              border: `1px solid ${COLORS.violet}55`,
              borderRadius: 20,
              padding: 30,
              display: "flex",
              flexDirection: "column",
              justifyContent: "space-between",
              gap: 18,
            }}
          >
            <div>
              <Badge
                label="codexctl-central · PostgreSQL HA"
                color={COLORS.violet}
                bg={COLORS.violetSoft}
                style={{ fontSize: 16, padding: "6px 14px" }}
              />
              <div
                style={{
                  marginTop: 16,
                  fontSize: 30,
                  fontWeight: 750,
                  lineHeight: 1.2,
                }}
              >
                Central Vault &amp; Teammate Lending
              </div>
              <div
                style={{
                  marginTop: 10,
                  fontSize: 19,
                  lineHeight: 1.5,
                  color: COLORS.textMuted,
                }}
              >
                Company SSO enrollment, single RefreshOwner lease across
                replicas, browser dashboard, and automatic lender priority
                backoff on borrowed accounts.
              </div>
              <div
                style={{
                  marginTop: 22,
                  display: "flex",
                  flexDirection: "column",
                  gap: 10,
                  fontSize: 17,
                  color: COLORS.text,
                }}
              >
                {[
                  "Multi-replica PostgreSQL HA with advisory refresh leases",
                  "Browser dashboard for accounts, loans, and enrolled devices",
                  "Instant device revocation without rotating team refresh tokens",
                ].map((bullet) => (
                  <div
                    key={bullet}
                    style={{ display: "flex", alignItems: "center", gap: 10 }}
                  >
                    <span style={{ color: COLORS.violet, fontWeight: 700 }}>
                      ▸
                    </span>
                    <span style={{ color: COLORS.textMuted }}>{bullet}</span>
                  </div>
                ))}
              </div>
            </div>

            <div
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 10,
                fontFamily: FONTS.mono,
                fontSize: 16,
              }}
            >
              <div
                style={{
                  padding: "12px 16px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  color: COLORS.text,
                }}
              >
                <span style={{ color: COLORS.violet }}>❯ </span>
                codexctl loans lend personal --to teammate@co.com
              </div>
              <div
                style={{
                  display: "grid",
                  gridTemplateColumns: "1fr 1fr",
                  gap: 12,
                }}
              >
                <div
                  style={{
                    padding: "12px 14px",
                    borderRadius: 12,
                    backgroundColor: "rgba(167, 139, 250, 0.10)",
                    border: `1px solid ${COLORS.violet}44`,
                  }}
                >
                  <div style={{ color: COLORS.violet, fontWeight: 700 }}>
                    Server Vault
                  </div>
                  <div
                    style={{
                      color: COLORS.textMuted,
                      fontSize: 14,
                      marginTop: 4,
                    }}
                  >
                    refresh_token encrypted at rest
                  </div>
                </div>
                <div
                  style={{
                    padding: "12px 14px",
                    borderRadius: 12,
                    backgroundColor: "rgba(16, 185, 129, 0.10)",
                    border: `1px solid ${COLORS.emerald}44`,
                  }}
                >
                  <div style={{ color: COLORS.emeraldBright, fontWeight: 700 }}>
                    Enrolled Machine
                  </div>
                  <div
                    style={{
                      color: COLORS.textMuted,
                      fontSize: 14,
                      marginTop: 4,
                    }}
                  >
                    short-lived access token only
                  </div>
                </div>
              </div>
            </div>
          </div>

          {/* Right card: Codex Desktop app-auth & state cap */}
          <div
            style={{
              flex: 1,
              opacity: rightSpring,
              transform: `translateY(${interpolate(rightSpring, [0, 1], [22, 0])}px)`,
              backgroundColor: COLORS.bgElevated,
              border: `1px solid ${COLORS.emerald}55`,
              borderRadius: 20,
              padding: 30,
              display: "flex",
              flexDirection: "column",
              justifyContent: "space-between",
              gap: 18,
            }}
          >
            <div>
              <Badge
                label="macOS Desktop app-auth & Diagnostics"
                color={COLORS.emeraldBright}
                bg={COLORS.emeraldSoft}
                style={{ fontSize: 16, padding: "6px 14px" }}
              />
              <div
                style={{
                  marginTop: 16,
                  fontSize: 30,
                  fontWeight: 750,
                  lineHeight: 1.2,
                }}
              >
                Keep ChatGPT Desktop Features Intact
              </div>
              <div
                style={{
                  marginTop: 10,
                  fontSize: 19,
                  lineHeight: 1.5,
                  color: COLORS.textMuted,
                }}
              >
                Background launchd agent refreshes short-lived{" "}
                <span style={{ fontFamily: FONTS.mono, color: COLORS.text }}>
                  chatgptAuthTokens
                </span>{" "}
                for Codex Desktop Apps, Meetings, and web search.
              </div>
              <div
                style={{
                  marginTop: 22,
                  display: "flex",
                  flexDirection: "column",
                  gap: 10,
                  fontSize: 17,
                  color: COLORS.text,
                }}
              >
                {[
                  "macOS launchd agent refreshes desktop tokens automatically",
                  "codexctl state cap compresses cold rollouts & checkpoints SQLite",
                  "codexctl doctor verifies CLI, server, app-auth, and disk state",
                ].map((bullet) => (
                  <div
                    key={bullet}
                    style={{ display: "flex", alignItems: "center", gap: 10 }}
                  >
                    <span
                      style={{ color: COLORS.emeraldBright, fontWeight: 700 }}
                    >
                      ▸
                    </span>
                    <span style={{ color: COLORS.textMuted }}>{bullet}</span>
                  </div>
                ))}
              </div>
            </div>

            <div
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 10,
                fontFamily: FONTS.mono,
                fontSize: 16,
              }}
            >
              <div
                style={{
                  padding: "12px 16px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  color: COLORS.emeraldBright,
                }}
              >
                ✔ codexctl app-auth enable --account work --allow-billing
              </div>
              <div
                style={{
                  padding: "12px 16px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  color: COLORS.cyan,
                }}
              >
                ✔ codexctl state cap --apply · SQLite &amp; archive capped
              </div>
              <div
                style={{
                  padding: "12px 16px",
                  borderRadius: 12,
                  backgroundColor: COLORS.surface,
                  border: `1px solid ${COLORS.border}`,
                  color: COLORS.textMuted,
                }}
              >
                ✔ codexctl doctor · CLI, server, app-auth &amp; ~/.codex OK
              </div>
            </div>
          </div>
        </div>
      </div>
    </SceneShell>
  );
};
