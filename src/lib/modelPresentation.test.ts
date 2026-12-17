import { describe, expect, it } from "vitest";
import type { InstalledModel } from "../types/domain";
import {
  formatRatingLine,
  formatRatingValue,
  getFriendlyModelName,
  getModelPresentation,
  isModelRecommended,
  ratingCircles,
} from "./modelPresentation";

const MODEL_CASES = [
  ["moss-transcribe-diarize-q8-0", "MOSS-Transcribe-Diarize Q8_0", "MOSS with speakers", 3, 3.5],
  ["moss-transcribe-diarize-0.9b-f16", "MOSS Transcribe + Diarize 0.9B F16", "MOSS · older CPU version", 1, 3.5],
  ["vibevoice-asr-6bit-mlx", "VibeVoice-ASR 6-bit MLX", "VibeVoice · Experimental", 1, 5],
  ["vibevoice-asr-8bit-mlx", "VibeVoice-ASR 8-bit MLX", "VibeVoice · older 8-bit version", 1, 5],
  ["qwen3-asr-1.7b-q6-k", "Qwen3-ASR-1.7B-Q6_K", "Qwen", 3.5, 3],
  ["qwen3-asr-1.7b-bf16", "Qwen3-ASR-1.7B", "Qwen · older CPU version", 2, 3],
  ["live-pair", "Live pair · Nemotron + Parakeet", "Live dictation", 5, 4],
  ["cohere-transcribe-q6-k", "Cohere Transcribe Q6_K", "Cohere · Live dictation final text", 4, 4.5],
  ["ggml-large-v3-turbo-q5_0-bin", "ggml-large-v3-turbo-q5_0.bin", "Whisper Turbo Compact", 3.5, 1],
  ["ggml-large-v3-turbo-bin", "ggml-large-v3-turbo.bin", "Whisper Turbo", 3.5, 2],
  ["ggml-medium-bin", "ggml-medium.bin", "Whisper Medium", 4, 1],
  ["ggml-small-bin", "ggml-small.bin", "Whisper Small", 5, 1],
] as const;

function installedModel(id: string, modelName: string): InstalledModel {
  return {
    id,
    engine: id.startsWith("qwen") ? "qwen3_asr_c" : "whisper.cpp",
    modelName,
    variant: "fixture",
    localPath: `/models/${modelName}`,
    sizeBytes: 1_600_000_000,
    isDefault: false,
    profile: "accurate",
  };
}

describe("model presentation", () => {
  it.each(MODEL_CASES)("maps %s to its friendly metadata", (id, technicalName, friendlyName, speed, accuracy) => {
    const presentation = getModelPresentation(installedModel(id, technicalName));
    expect(presentation.friendlyName).toBe(friendlyName);
    expect(presentation.technicalName).toBe(technicalName);
    expect(presentation.speed).toBe(speed);
    expect(presentation.accuracy).toBe(accuracy);
    expect(formatRatingLine(presentation)).toContain("Speed");
    expect(formatRatingLine(presentation)).toContain("Accuracy");
  });

  it("uses the requested recommendation contexts", () => {
    const qwen = getModelPresentation(installedModel("qwen3-asr-1.7b-q6-k", "Qwen3-ASR-1.7B-Q6_K"));
    const retiredQwen = getModelPresentation(installedModel("qwen3-asr-1.7b-bf16", "Qwen3-ASR-1.7B"));
    expect(retiredQwen.recommendedFor).toEqual([]);
    const turbo = getModelPresentation(installedModel("ggml-large-v3-turbo-bin", "ggml-large-v3-turbo.bin"));
    const medium = getModelPresentation(installedModel("ggml-medium-bin", "ggml-medium.bin"));
    const moss = getModelPresentation(installedModel("moss-transcribe-diarize-q8-0", "MOSS-Transcribe-Diarize Q8_0"));
    expect(isModelRecommended(qwen, "quick_dictate")).toBe(false);
    expect(isModelRecommended(qwen, "file_transcription")).toBe(true);
    expect(isModelRecommended(qwen, "shortcut_dictation")).toBe(false);
    const livePair = getModelPresentation(installedModel("live-pair", "Live pair · Nemotron + Parakeet"));
    expect(isModelRecommended(livePair, "shortcut_dictation")).toBe(true);
    expect(isModelRecommended(livePair, "quick_dictate")).toBe(true);
    expect(isModelRecommended(medium, "shortcut_dictation")).toBe(false);
    expect(isModelRecommended(turbo, "shortcut_dictation")).toBe(false);
    expect(moss.recommendedFor).toEqual([]);
    const vibevoice = getModelPresentation(installedModel("vibevoice-asr-6bit-mlx", "VibeVoice-ASR 6-bit MLX"));
    expect(isModelRecommended(vibevoice, "file_transcription")).toBe(true);
    const olderVibeVoice = getModelPresentation(installedModel("vibevoice-asr-8bit-mlx", "VibeVoice-ASR 8-bit MLX"));
    expect(isModelRecommended(olderVibeVoice, "file_transcription")).toBe(false);
  });

  it("spreads the catalog ratings over the whole scale", () => {
    const speeds = MODEL_CASES.map((entry) => entry[3]);
    const accuracies = MODEL_CASES.map((entry) => entry[4]);
    expect([Math.min(...speeds), Math.max(...speeds)]).toEqual([1, 5]);
    expect([Math.min(...accuracies), Math.max(...accuracies)]).toEqual([1, 5]);
  });

  it("renders five rating circles in half steps", () => {
    expect(ratingCircles(2.5)).toEqual(["full", "full", "half", "empty", "empty"]);
  });

  it("describes ratings for assistive technology", () => {
    expect(formatRatingLine({ speed: 2.5, accuracy: 4.5 })).toBe("Speed 2.5 of 5, Accuracy 4.5 of 5");
    expect(formatRatingValue("Speed", 0)).toBe("Speed not rated");
  });

  it("keeps custom filenames available while generating a readable fallback", () => {
    const custom = installedModel("custom-model", "ggml-base.en.bin");
    custom.engine = "whisper.cpp";
    custom.profile = "balanced";
    const presentation = getModelPresentation(custom);
    expect(presentation.friendlyName).toBe("Whisper Base EN");
    expect(presentation.technicalName).toBe("ggml-base.en.bin");
    expect(presentation.speed).toBe(4);
    expect(presentation.accuracy).toBe(3);
    expect(presentation.recommendedFor).toEqual([]);
    expect(getFriendlyModelName("ggml-medium.bin")).toBe("Whisper Medium");
  });
});
