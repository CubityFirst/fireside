"""Builds Twemoji.ttf, the colour (COLRv1) emoji font the client draws emoji with, from the SVGs
in https://github.com/discord/twemoji.

    git clone --depth 1 --filter=blob:none --sparse https://github.com/discord/twemoji
    git -C twemoji sparse-checkout set assets/svg
    pip install nanoemoji==0.16.0
    python build_font.py twemoji <empty work dir> Twemoji.ttf

Twemoji names files by code points ("1f468-200d-1f4bb.svg"); nanoemoji wants
"emoji_u1f468_200d_1f4bb.svg", so the SVGs are copied under that name first. The work dir keeps
nanoemoji's build cache, so a rebuild there only redoes what changed.
"""

import os
import shutil
import subprocess
import sys
import sysconfig
from pathlib import Path


def main(checkout: Path, work: Path, output: Path) -> None:
    svgs = work / "svg"
    shutil.rmtree(svgs, ignore_errors=True)
    svgs.mkdir(parents=True)
    for svg in sorted((checkout / "assets" / "svg").glob("*.svg")):
        shutil.copy2(svg, svgs / f"emoji_u{svg.stem.replace('-', '_')}.svg")
        # Twemoji leaves U+FE0F out of keycap names ("23-20e3"), but typed keycaps carry it
        # ("#", FE0F, 20E3), and it sits inside the sequence, so the ligature needs both forms.
        if svg.stem.endswith("-20e3") and "fe0f" not in svg.stem:
            base = svg.stem.removesuffix("-20e3")
            shutil.copy2(svg, svgs / f"emoji_u{base}_fe0f_20e3.svg")

    config = work / "twemoji.toml"
    config.write_text(
        "\n".join(
            [
                'family = "Twemoji"',
                f'output_file = "{output.name}"',
                'color_format = "glyf_colr_1"',
                "[axis]",
                "[master.regular]",
                'style_name = "Regular"',
                'srcs = ["svg/*.svg"]',
                "[master.regular.position]",
                "",
            ]
        )
    )
    # nanoemoji runs ninja, installed beside it (in a virtualenv that needn't be activated).
    scripts = Path(sysconfig.get_path("scripts"))
    env = {**os.environ, "PATH": f"{scripts}{os.pathsep}{os.environ.get('PATH', '')}"}
    subprocess.run(
        [str(scripts / "nanoemoji"), "--build_dir", str(work / "build"), str(config)], cwd=work, env=env, check=True
    )
    shutil.copy(work / "build" / output.name, output)


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    main(*(Path(arg).resolve() for arg in sys.argv[1:]))
