import { useEffect, useState, type ImgHTMLAttributes } from "react";

/** Small copies by picture address; "" = the picture is small already (or can't be copied). */
const copies = new Map<string, Promise<string>>();
const MAX_COPIES = 60;

/** `src` as a small picture (a data URL), or "" to show `src` itself. */
async function smallCopy(src: string, max: number): Promise<string> {
  const blob = await (await fetch(src)).blob();
  // A GIF would stop moving, an SVG has no size of its own.
  if (!/^image\/(png|jpe?g|webp|bmp)$/.test(blob.type)) return "";
  const full = await createImageBitmap(blob);
  try {
    const scale = max / Math.max(full.width, full.height);
    if (scale >= 1) return "";
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(full.width * scale));
    canvas.height = Math.max(1, Math.round(full.height * scale));
    // Read back at once: drawn in plain memory, so the graphics card never holds it.
    const draw = canvas.getContext("2d", { willReadFrequently: true });
    if (!draw) return "";
    draw.imageSmoothingQuality = "high";
    draw.drawImage(full, 0, 0, canvas.width, canvas.height);
    return canvas.toDataURL("image/webp", 0.85);
  } finally {
    full.close();
  }
}

function copyOf(src: string, max: number): Promise<string> {
  const key = `${max} ${src}`;
  const kept = copies.get(key);
  if (kept) return kept;
  const made = smallCopy(src, max).catch(() => "");
  copies.set(key, made);
  if (copies.size > MAX_COPIES) copies.delete(copies.keys().next().value as string);
  return made;
}

type Props = Omit<ImgHTMLAttributes<HTMLImageElement>, "src"> & {
  src: string;
  /** Longest side of the copy shown, in pixels. */
  max: number;
};

/**
 * A picture in a message, drawn from a small copy: a 2560 px screenshot takes 15 MB once
 * drawn, however small it is shown. The whole picture opens in the preview or lightbox.
 */
export function PreviewImage({ src, max, ...rest }: Props) {
  const plain = typeof createImageBitmap !== "function" || typeof fetch !== "function";
  const [shown, setShown] = useState({ of: "", src: "" });
  useEffect(() => {
    if (plain) return;
    let gone = false;
    void copyOf(src, max).then((small) => {
      if (!gone) setShown({ of: src, src: small || src });
    });
    return () => {
      gone = true;
    };
  }, [src, max, plain]);
  return <img {...rest} src={plain ? src : shown.of === src ? shown.src : undefined} />;
}
