"""Export and dynamically INT8-quantize ProsusAI/finbert into ONNX for news scoring.

Produces `sentiment-service/news_model_quant/` matching the directory layout of
`sentiment-service/model_quant/` (`model_quant.onnx`, `config.json`, `tokenizer.json`,
`tokenizer_config.json`, `vocab.txt`, `special_tokens_map.json`).
"""

from __future__ import annotations

import shutil
import tempfile
from pathlib import Path

from onnxruntime.quantization import QuantType, quantize_dynamic
from optimum.onnxruntime import ORTModelForSequenceClassification
from transformers import AutoTokenizer

MODEL_ID = "ProsusAI/finbert"
OUTPUT_DIR = Path("sentiment-service/news_model_quant")


def export_and_quantize(
    model_id: str = MODEL_ID,
    output_dir: Path = OUTPUT_DIR,
) -> None:
    output_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="finbert_onnx_") as tmp:
        tmp_path = Path(tmp)
        print(f"Exporting {model_id} to ONNX...")
        ort_model = ORTModelForSequenceClassification.from_pretrained(
            model_id,
            export=True,
        )
        tokenizer = AutoTokenizer.from_pretrained(model_id)
        ort_model.save_pretrained(tmp_path)
        tokenizer.save_pretrained(tmp_path)

        raw_onnx = tmp_path / "model.onnx"
        quant_onnx = output_dir / "model_quant.onnx"
        print(f"Quantizing {raw_onnx} -> {quant_onnx} (INT8 dynamic)...")
        quantize_dynamic(
            model_input=str(raw_onnx),
            model_output=str(quant_onnx),
            weight_type=QuantType.QInt8,
        )

        for filename in (
            "config.json",
            "tokenizer.json",
            "tokenizer_config.json",
            "vocab.txt",
            "special_tokens_map.json",
        ):
            src = tmp_path / filename
            if src.exists():
                shutil.copy2(src, output_dir / filename)

    size_mb = (output_dir / "model_quant.onnx").stat().st_size / (1024 * 1024)
    print(f"Exported quantized news model to {output_dir} ({size_mb:.1f} MB)")


if __name__ == "__main__":
    export_and_quantize()
