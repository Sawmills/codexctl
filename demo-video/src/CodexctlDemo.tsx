import React from "react";
import { linearTiming, TransitionSeries } from "@remotion/transitions";
import { fade } from "@remotion/transitions/fade";
import { SceneIntro } from "./scenes/SceneIntro";
import { SceneFleetStatus } from "./scenes/SceneFleetStatus";
import { SceneLaunchRecovery } from "./scenes/SceneLaunchRecovery";
import { SceneResetsGuards } from "./scenes/SceneResetsGuards";
import { SceneCentralDesktop } from "./scenes/SceneCentralDesktop";
import { SceneOutro } from "./scenes/SceneOutro";

export const DEMO_FPS = 30;
const TRANSITION_FRAMES = 12;

const SCENE_DURATIONS = {
  intro: 115,
  status: 145,
  launch: 155,
  resets: 140,
  central: 145,
  outro: 110,
} as const;

export const DEMO_DURATION_FRAMES =
  SCENE_DURATIONS.intro +
  SCENE_DURATIONS.status +
  SCENE_DURATIONS.launch +
  SCENE_DURATIONS.resets +
  SCENE_DURATIONS.central +
  SCENE_DURATIONS.outro -
  5 * TRANSITION_FRAMES;

export const CodexctlDemo: React.FC = () => {
  const timing = linearTiming({ durationInFrames: TRANSITION_FRAMES });

  return (
    <TransitionSeries>
      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.intro}>
        <SceneIntro />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.status}>
        <SceneFleetStatus />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.launch}>
        <SceneLaunchRecovery />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.resets}>
        <SceneResetsGuards />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.central}>
        <SceneCentralDesktop />
      </TransitionSeries.Sequence>
      <TransitionSeries.Transition presentation={fade()} timing={timing} />

      <TransitionSeries.Sequence durationInFrames={SCENE_DURATIONS.outro}>
        <SceneOutro />
      </TransitionSeries.Sequence>
    </TransitionSeries>
  );
};
