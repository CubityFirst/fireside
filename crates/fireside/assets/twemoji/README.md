# Twemoji

`Twemoji.ttf` is the colour emoji font the client draws every emoji with. It's built from the SVG
graphics of [Twemoji](https://github.com/discord/twemoji) 17.0 (`discord/twemoji` at commit
`187e1b77ee80532eb584bcf62a2266942fa39cf9`) by `build_font.py`, which compiles them into a COLRv1
font with [nanoemoji](https://github.com/googlefonts/nanoemoji). The graphics are unchanged apart
from that conversion.

Twemoji graphics are Copyright (c) 2014–2021 Twitter and Copyright (c) 2022–present Jason Sofonia &
Justine De Caires, licensed under [CC-BY 4.0](https://creativecommons.org/licenses/by/4.0/). The
font carries the same licence.

To update it, follow the steps at the top of `build_font.py`, then raise `NEWEST` in
`src/ui/emoji.rs` to the new Twemoji version.
