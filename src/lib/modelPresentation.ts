import type { ModelCapabilities, ModelProfile } from "../types/domain";

export type ModelPickerContext =
  | "shortcut_dictation"
  | "quick_dictate"
  | "file_transcription";

export interface PresentableModel {
  id: string;
  engine: string;
  modelName: string;
  sizeBytes: number;
  profile: ModelProfile;
  description?: string;
  requirements?: string | null;
  variant?: string;
  capabilities?: ModelCapabilities;
  licenseUrl?: string | null;
}

export interface ModelPresentation {
  id: string;
  friendlyName: string;
  technicalName: string;
  sizeBytes: number;
  speed: number;
  accuracy: number;
  description: string;
  technicalDetails: string;
  requirements: string | null;
  recommendedFor: ModelPickerContext[];
}

interface CatalogEntry {
  friendlyName: string;
  speed: number;
  accuracy: number;
  description: string;
  technicalDetails: string;
  recommendedFor: ModelPickerContext[];
  technicalNames: string[];
}

// Ratings are relative, spread over the full 1–5 range and rounded down to
// half steps, so none flatters an engine (0 means "not rated"). They come from
// Murmela's benchmark of 55 real recordings (German, English, French, mixed;
// one speaker, M3 Pro, app mode), run on 2 December 2026 with every engine on
// every clip:
// - accuracy: linear in word error rate, best engine 5 (VibeVoice 2.6 %),
//   worst 1 (Whisper Turbo Compact 7.1 %);
// - speed: linear in log(median wait after a short dictation), fastest 5
//   (Live dictation 0.25 s), slowest 1 (VibeVoice 9.4 s).
// Retired and hand-added engines were not in that run; their notes say where
// their ratings come from. Re-run the benchmark when engines change.
const MODEL_CATALOG: Record<string, CatalogEntry> = {
  "live-pair": {
    // 3.4 % WER, 0.25 s.
    friendlyName: "Live dictation", speed: 5, accuracy: 4,
    description: "Words appear while you speak. When you let go, a second pass rereads the whole recording and the text is pasted almost instantly. The best engine in Murmela's tests when you mix German and English. Works with the dictation shortcut and the record button, not for files.",
    technicalDetails: "Nemotron 3.5 ASR Streaming 0.6B (live) + Parakeet TDT 0.6B v3 (final) · CoreML · about 1.4 GB memory while loaded · five-minute limit",
    recommendedFor: ["shortcut_dictation", "quick_dictate"], technicalNames: ["Live pair · Nemotron + Parakeet"],
  },
  "qwen3-asr-1.7b-q6-k": {
    friendlyName: "Qwen",
    // 4.4 % WER (German 2.6 %, English 2.4 %, French 3.3 %, mixed 13.9 %), 0.72 s.
    speed: 3.5,
    accuracy: 3,
    description: "Very accurate in German, English and French, but less reliable when you switch languages mid-sentence. Runs on your Mac's graphics chip: a short dictation is ready in under a second, and long files take a fraction of their length.",
    technicalDetails: "Qwen3-ASR 1.7B · Q6_K GGUF · transcribe.cpp on Metal (GPU) · about 0.5 GB memory while loaded",
    recommendedFor: ["file_transcription"],
    technicalNames: ["Qwen3-ASR-1.7B-Q6_K", "qwen3-asr-1.7b-q6-k"],
  },
  // Retired download (R4/D3): installed copies keep working; the GPU build
  // above gives the same results about three times faster.
  "qwen3-asr-1.7b-bf16": {
    friendlyName: "Qwen · older CPU version",
    // Same accuracy as the GPU build (R4/D3); 2.45 s wait measured then.
    speed: 2,
    accuracy: 3,
    description: "The earlier Qwen download, which runs on the processor. The GPU version gives the same results about three times faster with a third of the download.",
    technicalDetails: "Qwen3-ASR 1.7B · BF16 · CPU inference",
    recommendedFor: [],
    technicalNames: ["Qwen3-ASR-1.7B", "qwen3-asr-1.7b-bf16"],
  },
  // R4/D7: not an engine; Live dictation's final pass when installed.
  "cohere-transcribe-q6-k": {
    friendlyName: "Cohere · Live dictation final text",
    // Rated as Live dictation with Cohere: 3.0 % WER, 0.53 s.
    speed: 4,
    accuracy: 4.5,
    description: "Makes Live dictation's final text more accurate: after you let go, it writes the dictation again on your Mac's graphics chip. Words still appear while you speak. In Murmela's tests an eighth to a quarter fewer mistakes, for about a third of a second more.",
    technicalDetails: "Cohere Transcribe 03-2026 · Q6_K GGUF · transcribe.cpp on Metal (GPU) · about 2 GB memory while loaded · Apache 2.0",
    recommendedFor: [],
    technicalNames: ["Cohere Transcribe Q6_K"],
  },
  "moss-transcribe-diarize-q8-0": {
    friendlyName: "MOSS with speakers",
    // 4.1 % WER, 0.98 s; long files at real-time factor 0.07.
    speed: 3,
    accuracy: 3.5,
    description: "Long recordings with speaker labels, timestamps and sound events, and it uses your vocabulary. Takes about a tenth of the recording's length, so it suits files more than dictation.",
    technicalDetails: "MOSS Transcribe-Diarize 0.9B · Q8_0 GGUF · transcribe.cpp on Metal (GPU) · about 1–2 GB memory while transcribing",
    recommendedFor: [],
    technicalNames: ["MOSS-Transcribe-Diarize Q8_0"],
  },
  "moss-transcribe-diarize-0.9b-f16": {
    friendlyName: "MOSS · older CPU version",
    // Same accuracy as the GPU build (R4/D5); real-time factor 0.92.
    speed: 1,
    accuracy: 3.5,
    description: "Replaced by MOSS on the graphics processor, which is about ten times faster. This copy no longer runs; delete it to free 1.8 GB.",
    technicalDetails: "MOSS Transcribe-Diarize 0.9B · F16 GGUF (moss-transcribe.cpp format) · retired",
    recommendedFor: [],
    technicalNames: ["MOSS Transcribe + Diarize 0.9B F16"],
  },
  "vibevoice-asr-6bit-mlx": {
    friendlyName: "VibeVoice · Experimental",
    // The 8-bit build's 2.6 % WER and 9.4 s, measured before the 6-bit switch:
    // same accuracy at 6 bits, long files at real-time factor 0.37 instead of
    // 0.59 (internal measurements). Speed stays 1 until re-run.
    speed: 1,
    accuracy: 5,
    description: "The most accurate engine in Murmela's tests in German, English and French, with speaker labels and your vocabulary, for recordings up to 60 minutes. Transcribes a recording in about a third of its length but needs about 11 GB of memory, so it is for files only and needs a Mac with 18 GB or more.",
    technicalDetails: "VibeVoice-ASR by Microsoft (MIT, published for research and development) · 6-bit MLX · Apple Silicon",
    recommendedFor: ["file_transcription"],
    technicalNames: ["VibeVoice-ASR 6-bit MLX"],
  },
  // Retired download (Dec 2026): installed copies keep working; the 6-bit
  // build above gives the same results faster with a smaller download.
  "vibevoice-asr-8bit-mlx": {
    friendlyName: "VibeVoice · older 8-bit version",
    // Same accuracy as the 6-bit build; about a fifth slower.
    speed: 1,
    accuracy: 5,
    description: "The earlier VibeVoice download. The 6-bit version gives the same results about a fifth faster with a 1.9 GB smaller download.",
    technicalDetails: "VibeVoice-ASR by Microsoft (MIT, published for research and development) · 8-bit MLX · Apple Silicon",
    recommendedFor: [],
    technicalNames: ["VibeVoice-ASR 8-bit MLX"],
  },
  "ggml-large-v3-turbo-q5_0-bin": {
    friendlyName: "Whisper Turbo Compact",
    // 7.1 % WER, 0.77 s.
    speed: 3.5,
    accuracy: 1,
    description: "The smallest download and a dependable fallback for almost any language. Less accurate than Qwen or Live dictation, and weak when you switch languages.",
    technicalDetails: "Whisper large-v3-turbo · Q5_0 quantized · transcribe.cpp on Metal (GPU) · about 0.9 GB memory while loaded",
    recommendedFor: [],
    technicalNames: ["ggml-large-v3-turbo-q5_0.bin"],
  },
  "ggml-large-v3-turbo-bin": {
    friendlyName: "Whisper Turbo",
    // Hand-added only, not measured on the GPU helper: estimated from its
    // October ratios to Whisper Turbo Compact (fewer errors, same speed).
    speed: 3.5,
    accuracy: 2,
    description: "Solid for single-language dictation. Tends to drop or translate words when you switch languages mid-recording.",
    technicalDetails: "Whisper large-v3-turbo · F16 · transcribe.cpp on Metal (GPU)",
    recommendedFor: [],
    technicalNames: ["ggml-large-v3-turbo.bin"],
  },
  "ggml-medium-bin": {
    friendlyName: "Whisper Medium",
    // Hand-added only; estimated like Whisper Turbo (more errors, a bit faster).
    speed: 4,
    accuracy: 1,
    description: "Good on short single-language dictation, but less accurate on long recordings and weak when you switch languages.",
    technicalDetails: "Whisper medium · F16 · transcribe.cpp on Metal (GPU)",
    recommendedFor: [],
    technicalNames: ["ggml-medium.bin"],
  },
  "ggml-small-bin": {
    friendlyName: "Whisper Small",
    // Hand-added only; estimated like Whisper Turbo (about 3× faster).
    speed: 5,
    accuracy: 1,
    description: "Small and usually fast, but noticeably less accurate, and occasionally slow on short clips.",
    technicalDetails: "Whisper small · F16 · transcribe.cpp on Metal (GPU)",
    recommendedFor: [],
    technicalNames: ["ggml-small.bin"],
  },
};

const CATALOG_BY_TECHNICAL_NAME = new Map<string, [string, CatalogEntry]>();
for (const [id, entry] of Object.entries(MODEL_CATALOG)) {
  for (const technicalName of entry.technicalNames) {
    CATALOG_BY_TECHNICAL_NAME.set(normalizeTechnicalName(technicalName), [id, entry]);
  }
}

export function getModelPresentation(
  model: PresentableModel,
): ModelPresentation {
  const directEntry = MODEL_CATALOG[model.id];
  const technicalEntry = CATALOG_BY_TECHNICAL_NAME.get(normalizeTechnicalName(model.modelName));
  const entry = directEntry ?? technicalEntry?.[1];
  const canonicalId = directEntry ? model.id : technicalEntry?.[0] ?? model.id;

  if (entry) {
    return {
      id: canonicalId,
      friendlyName: entry.friendlyName,
      technicalName: model.modelName,
      sizeBytes: model.sizeBytes,
      speed: entry.speed,
      accuracy: entry.accuracy,
      description: entry.description,
      technicalDetails: entry.technicalDetails,
      requirements: model.requirements ?? null,
      recommendedFor: entry.recommendedFor,
    };
  }

  const ratings = ratingsForProfile(model.profile);
  return {
    id: model.id,
    friendlyName: humanizeTechnicalName(model.modelName, model.engine),
    technicalName: model.modelName,
    sizeBytes: model.sizeBytes,
    speed: ratings.speed,
    accuracy: ratings.accuracy,
    description: "Added to the models folder by hand. Murmela has not verified it; use it at your own risk.",
    technicalDetails: [model.engine, model.variant].filter(Boolean).join(" · "),
    requirements: model.requirements ?? null,
    recommendedFor: [],
  };
}

export function getFriendlyModelName(
  model: Pick<PresentableModel, "id" | "engine" | "modelName" | "sizeBytes" | "profile"> | string | null | undefined,
): string {
  if (!model) return "Missing model";
  if (typeof model !== "string") return getModelPresentation(model).friendlyName;

  const entry = CATALOG_BY_TECHNICAL_NAME.get(normalizeTechnicalName(model));
  if (entry) return entry[1].friendlyName;
  return humanizeTechnicalName(model, "");
}

export function isModelRecommended(
  presentation: ModelPresentation,
  context: ModelPickerContext,
): boolean {
  return presentation.recommendedFor.includes(context);
}

/** Ratings run 0–5 in half steps; 0 means "not rated". */
export type RatingCircle = "full" | "half" | "empty";

export function normalizeRating(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.max(0, Math.min(5, Math.round(value * 2) / 2));
}

export function ratingCircles(value: number): RatingCircle[] {
  const rating = normalizeRating(value);
  return Array.from({ length: 5 }, (_, index) => {
    if (rating >= index + 1) return "full";
    if (rating >= index + 0.5) return "half";
    return "empty";
  });
}

export function formatRatingValue(label: string, value: number): string {
  if (value === 0) return `${label} not rated`;
  return `${label} ${normalizeRating(value)} of 5`;
}

export function formatRatingLine(presentation: Pick<ModelPresentation, "speed" | "accuracy">) {
  return `${formatRatingValue("Speed", presentation.speed)}, ${formatRatingValue("Accuracy", presentation.accuracy)}`;
}

export function recommendationLabel(context: ModelPickerContext) {
  switch (context) {
    case "shortcut_dictation":
      return "the dictation shortcut";
    case "quick_dictate":
      return "the record button";
    case "file_transcription":
      return "files";
  }
}

const WORKFLOW_LABELS: Record<ModelPickerContext, string> = {
  shortcut_dictation: "Shortcut",
  quick_dictate: "Record button",
  file_transcription: "Files",
};

/** "Shortcut · Record button · Files": where an engine can be used. Engines
 * without capability data run everywhere. */
export function formatWorkflows(capabilities: ModelCapabilities | undefined) {
  const contexts: ModelPickerContext[] = capabilities?.supportedContexts ?? [
    "shortcut_dictation",
    "quick_dictate",
    "file_transcription",
  ];
  return contexts.map((context) => WORKFLOW_LABELS[context]).join(" · ");
}

function ratingsForProfile(profile: ModelProfile) {
  switch (profile) {
    case "fast":
      return { speed: 5, accuracy: 2 };
    case "balanced":
      return { speed: 4, accuracy: 3 };
    case "accurate":
      return { speed: 3, accuracy: 4 };
  }
}

function normalizeTechnicalName(value: string) {
  return value.trim().toLocaleLowerCase();
}

function humanizeTechnicalName(modelName: string, engine: string) {
  const fileName = modelName.split(/[\\/]/).pop() ?? modelName;
  const cleaned = fileName
    .replace(/\.bin$/i, "")
    .replace(/^ggml[-_]/i, "")
    .replace(/\.en$/i, " EN")
    .replace(/[-_]+/g, " ")
    .replace(/\s+/g, " ")
    .trim();
  const titled = cleaned
    .split(" ")
    .map((part) => {
      if (/^(q\d|f\d|bf\d|fp\d|en)$/i.test(part)) return part.toUpperCase();
      return `${part.charAt(0).toUpperCase()}${part.slice(1)}`;
    })
    .join(" ");
  if (engine.toLocaleLowerCase().includes("whisper") && !/^whisper\b/i.test(titled)) {
    return `Whisper ${titled}`;
  }
  return titled || modelName;
}

