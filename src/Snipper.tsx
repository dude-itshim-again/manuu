import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

interface SnipperFrameDto {
  data_url: string;
  pixel_width: number;
  pixel_height: number;
}

interface DragRect {
  startX: number;
  startY: number;
  currX: number;
  currY: number;
}

export function Snipper() {
  const [frame, setFrame] = useState<SnipperFrameDto | null>(null);
  const [drag, setDrag] = useState<DragRect | null>(null);
  const [busy, setBusy] = useState(false);

  const cancel = useCallback(async () => {
    try {
      await invoke("cancel_snipper");
    } catch {
      // ignore
    }
  }, []);

  useEffect(() => {
    void invoke<SnipperFrameDto>("get_snipper_frame")
      .then((dto) => setFrame(dto))
      .catch(() => {
        void cancel();
      });

    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        void cancel();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [cancel]);

  const normalizedBox = drag
    ? {
        left: Math.min(drag.startX, drag.currX),
        top: Math.min(drag.startY, drag.currY),
        width: Math.abs(drag.currX - drag.startX),
        height: Math.abs(drag.currY - drag.startY),
      }
    : null;

  const handleMouseUp = async () => {
    if (!drag || !frame || busy) return;
    const box = {
      left: Math.min(drag.startX, drag.currX),
      top: Math.min(drag.startY, drag.currY),
      width: Math.abs(drag.currX - drag.startX),
      height: Math.abs(drag.currY - drag.startY),
    };
    setDrag(null);

    if (box.width < 6 || box.height < 6) {
      return;
    }

    setBusy(true);
    const scaleX = frame.pixel_width / Math.max(1, window.innerWidth);
    const scaleY = frame.pixel_height / Math.max(1, window.innerHeight);

    try {
      await invoke("complete_snipper_ocr", {
        x: Math.round(box.left * scaleX),
        y: Math.round(box.top * scaleY),
        width: Math.round(box.width * scaleX),
        height: Math.round(box.height * scaleY),
      });
    } catch {
      await cancel();
    }
  };

  return (
    <div
      className="snipper-overlay"
      onMouseDown={(e) => {
        if (e.button !== 0 || busy) return;
        setDrag({
          startX: e.clientX,
          startY: e.clientY,
          currX: e.clientX,
          currY: e.clientY,
        });
      }}
      onMouseMove={(e) => {
        if (!drag || busy) return;
        setDrag((prev) =>
          prev ? { ...prev, currX: e.clientX, currY: e.clientY } : null,
        );
      }}
      onMouseUp={() => void handleMouseUp()}
    >
      {frame && (
        <img
          src={frame.data_url}
          alt="Frozen screen"
          className="snipper-bg"
          draggable={false}
        />
      )}
      <div className="snipper-tint" />
      <div className="snipper-hud">
        Drag a region to copy screen text via Offline OCR · <kbd>Esc</kbd> Cancel
      </div>
      {normalizedBox && normalizedBox.width > 2 && normalizedBox.height > 2 && (
        <div
          className="snipper-selection"
          style={{
            left: normalizedBox.left,
            top: normalizedBox.top,
            width: normalizedBox.width,
            height: normalizedBox.height,
          }}
        />
      )}
    </div>
  );
}

export default Snipper;
