# Third-party notices: audio libraries

Fireside's desktop app includes the audio libraries below. This file has their copyright lines and
licences, as those licences ask of anyone passing on the binaries.

**What it covers:** noise suppression and echo cancellation on Windows, Linux and macOS, meaning
nnnoiseless (RNNoise), sonora (WebRTC audio processing), deep-filter-rt with the DeepFilterNet3
model, tract, and the packages that came into the app with them.

**What it doesn't cover:** everything else in the app, the server and the browser client. That
includes packages these libraries use but the app already had (such as `log` and `num-traits`), Opus,
the interface toolkit, fonts, networking and the Rust standard library. This is not a complete list
of Fireside's third-party software.

Fireside itself is under the PolyForm Noncommercial License 1.0.0, see `LICENSE` in its repository.
That licence doesn't apply to the libraries here, which keep their own. Where a library offers a
choice that includes the MIT licence, it is used here under the MIT licence.

The texts are copied from the packages' sources on crates.io, except where a section names another
source. Versions are those in `Cargo.lock`.

## nnnoiseless (RNNoise)

nnnoiseless 0.5.2, a Rust port of RNNoise with its trained model.
<https://github.com/jneem/nnnoiseless>. BSD-3-Clause.

```text
Copyright (c) 2020, Joe Neeman
Copyright (c) 2017, Mozilla
Copyright (c) 2007-2017, Jean-Marc Valin
Copyright (c) 2005-2017, Xiph.Org Foundation
Copyright (c) 2003-2004, Mark Borgerding

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

- Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.

- Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.

- Neither the name of the Xiph.Org Foundation nor the names of its
contributors may be used to endorse or promote products derived from
this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED.  IN NO EVENT SHALL THE FOUNDATION
OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## sonora (WebRTC audio processing)

sonora, sonora-aec3, sonora-agc2, sonora-common-audio, sonora-fft, sonora-ns and sonora-simd
0.3.0, a Rust port of WebRTC's audio processing. <https://github.com/dignifiedquire/sonora>.
BSD-3-Clause.

```text
Copyright (c) 2011, The WebRTC Project Authors. All rights reserved.
Copyright (c) 2016, Arun Raghavan and contributors. All rights reserved.
Copyright (c) 2026, dignifiedquire. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

  * Redistributions of source code must retain the above copyright
    notice, this list of conditions and the following disclaimer.

  * Redistributions in binary form must reproduce the above copyright
    notice, this list of conditions and the following disclaimer in
    the documentation and/or other materials provided with the
    distribution.

  * Neither the name of Google nor the names of its contributors may
    be used to endorse or promote products derived from this software
    without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

sonora-fft also ports two FFT libraries that WebRTC includes. Its package has no notices for them, so
these are WebRTC's and Chromium's copies.

PFFFT, from <https://chromium.googlesource.com/chromium/src/+/main/third_party/pffft/LICENSE>:

```text
Copyright (c) 2013  Julien Pommier ( pommier@modartt.com )

Based on original fortran 77 code from FFTPACKv4 from NETLIB,
authored by Dr Paul Swarztrauber of NCAR, in 1985.

As confirmed by the NCAR fftpack software curators, the following
FFTPACKv5 license applies to FFTPACKv4 sources. My changes are
released under the same terms.

FFTPACK license:

http://www.cisl.ucar.edu/css/software/fftpack5/ftpk.html

Copyright (c) 2004 the University Corporation for Atmospheric
Research ("UCAR"). All rights reserved. Developed by NCAR's
Computational and Information Systems Laboratory, UCAR,
www.cisl.ucar.edu.

Redistribution and use of the Software in source and binary forms,
with or without modification, is permitted provided that the
following conditions are met:

- Neither the names of NCAR's Computational and Information Systems
Laboratory, the University Corporation for Atmospheric Research,
nor the names of its sponsors or contributors may be used to
endorse or promote products derived from this Software without
specific prior written permission.

- Redistributions of source code must retain the above copyright
notices, this list of conditions, and the disclaimer below.

- Redistributions in binary form must reproduce the above copyright
notice, this list of conditions, and the disclaimer below in the
documentation and/or other materials provided with the
distribution.

THIS SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING, BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE CONTRIBUTORS OR COPYRIGHT
HOLDERS BE LIABLE FOR ANY CLAIM, INDIRECT, INCIDENTAL, SPECIAL,
EXEMPLARY, OR CONSEQUENTIAL DAMAGES OR OTHER LIABILITY, WHETHER IN AN
ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS WITH THE
SOFTWARE.
```

Ooura FFT, from
<https://webrtc.googlesource.com/src/+/main/common_audio/third_party/ooura/LICENSE>:

```text
/*
 * http://www.kurims.kyoto-u.ac.jp/~ooura/fft.html
 * Copyright Takuya OOURA, 1996-2001
 *
 * You may use, copy, modify and distribute this code for any purpose (include
 * commercial use) and without fee. Please refer to this package when you modify
 * this code.
 */
```

## deep-filter-rt and the DeepFilterNet3 model

deep-filter-rt 0.2.0, MIT or Apache-2.0, used under the MIT licence. The model built into the
app is under the same licence. The package's own notice:

```text
### Origin

This crate is a vendored copy of `deep_filter` (folder `libDF`) from
[DeepFilterNet](https://github.com/Rikorose/DeepFilterNet) by Hendrik Schröter, taken without its
history at commit
[`d375b2d`](https://github.com/Rikorose/DeepFilterNet/tree/d375b2d8309e0935d165700c91da9de862a99c31)
(2024-10-17). It's licensed under MIT or Apache-2.0, like the original, see `LICENSE`,
`LICENSE-MIT` and `LICENSE-APACHE`.

The DeepFilterNet3 model in `models/DeepFilterNet3/` is the content of upstream's
`models/DeepFilterNet3_onnx.tar.gz` at the same commit, unpacked and otherwise unchanged. Its
weights are licensed like the code, as upstream's README states since commit
[`7b14b89`](https://github.com/Rikorose/DeepFilterNet/commit/7b14b89) (2026-11-06).

### Changes

`src/lib.rs` and `src/tract.rs` are modified, all other source files of upstream are removed:

- renamed from `deep_filter` (library `df`) to `deep-filter-rt`, the version starts again at 0.1.0
- reduced to the real-time inference: the training, dataset and augmentation code, the transforms,
  the C API, the WASM bindings, the logging bridge and the binaries are removed, and with them all
  features but `timings`
- the model is embedded from its unpacked files: `DfParams::new` takes a model directory and
  `DfParams::from_bytes` the config and the three ONNX files instead of a `tar.gz` archive
- updated to tract 0.23 (from 0.21), ndarray 0.17 (from 0.15) and itertools 0.15, edition 2024
- unused functions removed, clippy and rustfmt fixes, typos in comments fixed
- the inline unit tests are replaced by `tests/model.rs`

The changes after this are in the history of the repository.
```

The copyright line is in the list below, followed by the licence.

## Packages under the MIT licence

tract (<https://github.com/sonos/tract>) and the other packages. They share the licence text after
the list.

- anymap3 1.1.0
  - Copyright © 2014–2022 Chris Morgan (its COPYING offers the MIT licence by link)
- array-init 2.1.0
  - Copyright (c) 2017-2020 The array-init developers
- bit-set 0.11.1, bit-vec 0.10.2
  - Copyright (c) 2023 The Rust Project Developers
- const-random 0.1.20, const-random-macro 0.1.18, hashbrown 0.14.5
  - Copyright (c) 2016 Amanieu d'Antras
- crossbeam-deque 0.8.8
  - Copyright (c) 2019 The Crossbeam Project Developers
- crunchy 0.2.4
  - Copyright 2017-2023 Eira Fransham.
- deep-filter-rt 0.2.0
  - Copyright (c) 2021 Hendrik Schröter
- derive-new 0.7.0
  - Copyright (c) 2017-2021 nrc (Nick Cameron) and the derive-new contributors
- derive_more 2.1.1, derive_more-impl 2.1.1
  - Copyright (c) 2016 Jelte Fennema
- dlv-list 0.5.2
  - Copyright (c) 2022 Scott Godwin
- downcast-rs 2.0.2
  - Copyright (c) 2020 Ashish Myles and contributors
- dyn-clone 1.0.20, dyn-hash 1.0.0, erased-serde 0.4.12, inventory 0.3.27, rustversion 1.0.23, typeid 1.0.3
  - no copyright line in the licence file; authors: David Tolnay
- easyfft 0.4.2, generic_singleton 0.5.3, rustfft 6.4.1, strength_reduce 0.2.4
  - Copyright (c) 2015 The RustFFT Developers
- float-ord 0.3.2
  - Copyright (c) 2015 The rust-float-ord Developers
- itertools 0.15.0, maplit 1.0.2, rawpointer 0.2.1
  - Copyright (c) 2015 (no name given; author: bluss)
- matrixmultiply 0.3.11
  - Copyright (c) 2016 - 2023 Ulrik Sverdrup "bluss"
  - Copyright (c) 2018 R. Janis Goldschmidt
  - Copyright (c) 2021 DutchGhost [constparse.rs]
- memmap2 0.9.12
  - Copyright (c) 2020 Yevhenii Reizner
  - Copyright (c) 2015 Dan Burkert
- metrics 0.24.6
  - Copyright (c) 2021 Metrics Contributors
- ndarray 0.17.2
  - Copyright (c) 2015 - 2021 Ulrik Sverdrup "bluss", Jim Turner, and ndarray developers
- nom 8.0.0
  - Copyright (c) 2014-2019 Geoffroy Couprie
- nom-language 0.1.0
  - Copyright (c) 2014-2019 Geoffroy Couprie (no licence file in the package; line from `nom`, same repository)
- num-bigint 0.4.8, num-complex 0.4.6, num-rational 0.4.2
  - Copyright (c) 2014 The Rust Project Developers
- ordered-multimap 0.7.3
  - Copyright (c) 2018 sgodwincs
- pastey 0.2.3
  - no copyright line in the licence file; authors: Aditya Kumar, David Tolnay
- primal-check 0.3.4
  - Copyright (c) 2014 Huon Wilson
- rand_distr 0.6.0
  - Copyright 2018 Developers of the Rand project
- rapidhash 4.5.1
  - Copyright (c) 2024 Liam Gray <gmail@liamg.me>
- rayon 1.12.0, rayon-core 1.13.0
  - Copyright (c) 2010 The Rust Project Developers
- realfft 3.5.1
  - Copyright (c) 2020 Henrik Enquist and RealFFT contributors
- rust-ini 0.21.3
  - Copyright (c) 2014 Y. T. CHUNG
- same-file 1.0.6, winapi-util 0.1.11
  - Copyright (c) 2017 Andrew Gallant
- string-interner 0.20.0
  - Copyright (c) 2020 by Robin Freyler
- tract-core 0.23.12, tract-data 0.23.12, tract-hir 0.23.12, tract-linalg 0.23.12, tract-nnef 0.23.12, tract-onnx 0.23.12, tract-onnx-opl 0.23.12, tract-pulse 0.23.12, tract-pulse-opl 0.23.12
  - no copyright line in the licence file; authors: Mathieu Poumeyrol
- tract-extra 0.23.12
  - no licence file in the package, text from the same repository's other packages; authors: Mathieu Poumeyrol
- tract-transformers 0.23.12
  - no licence file in the package, text from the same repository's other packages; authors: Mathieu Poumeyrol, Louis Chouraki
- transpose 0.2.3
  - Copyright (c) 2022 The transpose Developers
- unicode-xid 0.2.6
  - Copyright (c) 2015 The Rust Project Developers
- walkdir 3.1.1
  - Copyright (c) 2015 Andrew Gallant
- xattr 1.7.0
  - Copyright (c) 2015 Steven Allen
- ONNX format definitions, in tract-onnx
  - Copyright (c) Facebook Inc. and Microsoft Corporation.
- libm 0.2.16
  - Copyright (c) 2018 Jorge Aparicio, and the authors listed under "libm" below

```text
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### bytemuck_derive

bytemuck_derive 1.12.1, whose MIT text differs slightly:

```text
MIT License

Copyright (c) 2019 Daniel "Lokathor" Gee.

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice (including the next paragraph) shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

### libm

The rest of libm's licence file, about the works it is derived from:

```text
This Rust library contains the following copyrights:

    Copyright (c) 2018 Jorge Aparicio

Portions of this software are derived from third-party works licensed under
terms compatible with the above MIT license:

* musl libc https://www.musl-libc.org/. This library contains the following
  copyright:

      Copyright © 2005-2020 Rich Felker, et al.

* The CORE-MATH project https://core-math.gitlabpages.inria.fr/. CORE-MATH
  routines are available under the MIT license on a per-file basis.

The musl libc COPYRIGHT file also includes the following notice relevant to
math portions of the library:

------------------------------------------------------------------------------
Much of the math library code (src/math/* and src/complex/*) is
Copyright © 1993,2004 Sun Microsystems or
Copyright © 2003-2011 David Schultz or
Copyright © 2003-2009 Steven G. Kargl or
Copyright © 2003-2009 Bruce D. Evans or
Copyright © 2008 Stephen L. Moshier or
Copyright © 2017-2018 Arm Limited
and labelled as such in comments in the individual source files. All
have been licensed under extremely permissive terms.
------------------------------------------------------------------------------

Copyright notices are retained in src/* files where relevant.
```

Its `exp2` and `exp2f` carry this notice:

```text
Copyright (c) 2005 David Schultz <das@FreeBSD.ORG>
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:
1. Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the distribution.

THIS SOFTWARE IS PROVIDED BY THE AUTHOR AND CONTRIBUTORS ``AS IS'' AND
ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED.  IN NO EVENT SHALL THE AUTHOR OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS
OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION)
HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT
LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY
OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF
SUCH DAMAGE.
```

## Packages under the Apache License 2.0

- prost 0.14.6 and prost-derive 0.14.6
  - no copyright line in their licence file; authors: Dan Burkert, Lucio Franco, Casper Meijn, Tokio Contributors
- NNEF standard library definitions (`stdlib.nnef`), in tract-nnef
  - Copyright (c) 2017 The Khronos Group Inc.

```text
                              Apache License
                        Version 2.0, January 2004
                     http://www.apache.org/licenses/

TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION

1. Definitions.

   "License" shall mean the terms and conditions for use, reproduction,
   and distribution as defined by Sections 1 through 9 of this document.

   "Licensor" shall mean the copyright owner or entity authorized by
   the copyright owner that is granting the License.

   "Legal Entity" shall mean the union of the acting entity and all
   other entities that control, are controlled by, or are under common
   control with that entity. For the purposes of this definition,
   "control" means (i) the power, direct or indirect, to cause the
   direction or management of such entity, whether by contract or
   otherwise, or (ii) ownership of fifty percent (50%) or more of the
   outstanding shares, or (iii) beneficial ownership of such entity.

   "You" (or "Your") shall mean an individual or Legal Entity
   exercising permissions granted by this License.

   "Source" form shall mean the preferred form for making modifications,
   including but not limited to software source code, documentation
   source, and configuration files.

   "Object" form shall mean any form resulting from mechanical
   transformation or translation of a Source form, including but
   not limited to compiled object code, generated documentation,
   and conversions to other media types.

   "Work" shall mean the work of authorship, whether in Source or
   Object form, made available under the License, as indicated by a
   copyright notice that is included in or attached to the work
   (an example is provided in the Appendix below).

   "Derivative Works" shall mean any work, whether in Source or Object
   form, that is based on (or derived from) the Work and for which the
   editorial revisions, annotations, elaborations, or other modifications
   represent, as a whole, an original work of authorship. For the purposes
   of this License, Derivative Works shall not include works that remain
   separable from, or merely link (or bind by name) to the interfaces of,
   the Work and Derivative Works thereof.

   "Contribution" shall mean any work of authorship, including
   the original version of the Work and any modifications or additions
   to that Work or Derivative Works thereof, that is intentionally
   submitted to Licensor for inclusion in the Work by the copyright owner
   or by an individual or Legal Entity authorized to submit on behalf of
   the copyright owner. For the purposes of this definition, "submitted"
   means any form of electronic, verbal, or written communication sent
   to the Licensor or its representatives, including but not limited to
   communication on electronic mailing lists, source code control systems,
   and issue tracking systems that are managed by, or on behalf of, the
   Licensor for the purpose of discussing and improving the Work, but
   excluding communication that is conspicuously marked or otherwise
   designated in writing by the copyright owner as "Not a Contribution."

   "Contributor" shall mean Licensor and any individual or Legal Entity
   on behalf of whom a Contribution has been received by Licensor and
   subsequently incorporated within the Work.

2. Grant of Copyright License. Subject to the terms and conditions of
   this License, each Contributor hereby grants to You a perpetual,
   worldwide, non-exclusive, no-charge, royalty-free, irrevocable
   copyright license to reproduce, prepare Derivative Works of,
   publicly display, publicly perform, sublicense, and distribute the
   Work and such Derivative Works in Source or Object form.

3. Grant of Patent License. Subject to the terms and conditions of
   this License, each Contributor hereby grants to You a perpetual,
   worldwide, non-exclusive, no-charge, royalty-free, irrevocable
   (except as stated in this section) patent license to make, have made,
   use, offer to sell, sell, import, and otherwise transfer the Work,
   where such license applies only to those patent claims licensable
   by such Contributor that are necessarily infringed by their
   Contribution(s) alone or by combination of their Contribution(s)
   with the Work to which such Contribution(s) was submitted. If You
   institute patent litigation against any entity (including a
   cross-claim or counterclaim in a lawsuit) alleging that the Work
   or a Contribution incorporated within the Work constitutes direct
   or contributory patent infringement, then any patent licenses
   granted to You under this License for that Work shall terminate
   as of the date such litigation is filed.

4. Redistribution. You may reproduce and distribute copies of the
   Work or Derivative Works thereof in any medium, with or without
   modifications, and in Source or Object form, provided that You
   meet the following conditions:

   (a) You must give any other recipients of the Work or
       Derivative Works a copy of this License; and

   (b) You must cause any modified files to carry prominent notices
       stating that You changed the files; and

   (c) You must retain, in the Source form of any Derivative Works
       that You distribute, all copyright, patent, trademark, and
       attribution notices from the Source form of the Work,
       excluding those notices that do not pertain to any part of
       the Derivative Works; and

   (d) If the Work includes a "NOTICE" text file as part of its
       distribution, then any Derivative Works that You distribute must
       include a readable copy of the attribution notices contained
       within such NOTICE file, excluding those notices that do not
       pertain to any part of the Derivative Works, in at least one
       of the following places: within a NOTICE text file distributed
       as part of the Derivative Works; within the Source form or
       documentation, if provided along with the Derivative Works; or,
       within a display generated by the Derivative Works, if and
       wherever such third-party notices normally appear. The contents
       of the NOTICE file are for informational purposes only and
       do not modify the License. You may add Your own attribution
       notices within Derivative Works that You distribute, alongside
       or as an addendum to the NOTICE text from the Work, provided
       that such additional attribution notices cannot be construed
       as modifying the License.

   You may add Your own copyright statement to Your modifications and
   may provide additional or different license terms and conditions
   for use, reproduction, or distribution of Your modifications, or
   for any such Derivative Works as a whole, provided Your use,
   reproduction, and distribution of the Work otherwise complies with
   the conditions stated in this License.

5. Submission of Contributions. Unless You explicitly state otherwise,
   any Contribution intentionally submitted for inclusion in the Work
   by You to the Licensor shall be under the terms and conditions of
   this License, without any additional terms or conditions.
   Notwithstanding the above, nothing herein shall supersede or modify
   the terms of any separate license agreement you may have executed
   with Licensor regarding such Contributions.

6. Trademarks. This License does not grant permission to use the trade
   names, trademarks, service marks, or product names of the Licensor,
   except as required for reasonable and customary use in describing the
   origin of the Work and reproducing the content of the NOTICE file.

7. Disclaimer of Warranty. Unless required by applicable law or
   agreed to in writing, Licensor provides the Work (and each
   Contributor provides its Contributions) on an "AS IS" BASIS,
   WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or
   implied, including, without limitation, any warranties or conditions
   of TITLE, NON-INFRINGEMENT, MERCHANTABILITY, or FITNESS FOR A
   PARTICULAR PURPOSE. You are solely responsible for determining the
   appropriateness of using or redistributing the Work and assume any
   risks associated with Your exercise of permissions under this License.

8. Limitation of Liability. In no event and under no legal theory,
   whether in tort (including negligence), contract, or otherwise,
   unless required by applicable law (such as deliberate and grossly
   negligent acts) or agreed to in writing, shall any Contributor be
   liable to You for damages, including any direct, indirect, special,
   incidental, or consequential damages of any character arising as a
   result of this License or out of the use or inability to use the
   Work (including but not limited to damages for loss of goodwill,
   work stoppage, computer failure or malfunction, or any and all
   other commercial damages or losses), even if such Contributor
   has been advised of the possibility of such damages.

9. Accepting Warranty or Additional Liability. While redistributing
   the Work or Derivative Works thereof, You may choose to offer,
   and charge a fee for, acceptance of support, warranty, indemnity,
   or other liability obligations and/or rights consistent with this
   License. However, in accepting such obligations, You may act only
   on Your own behalf and on Your sole responsibility, not on behalf
   of any other Contributor, and only if You agree to indemnify,
   defend, and hold each Contributor harmless for any liability
   incurred by, or claims asserted against, such Contributor by reason
   of your accepting any such warranty or additional liability.

END OF TERMS AND CONDITIONS

APPENDIX: How to apply the Apache License to your work.

   To apply the Apache License to your work, attach the following
   boilerplate notice, with the fields enclosed by brackets "[]"
   replaced with your own identifying information. (Don't include
   the brackets!)  The text should be enclosed in the appropriate
   comment syntax for the file format. We also recommend that a
   file or class name and description of purpose be included on the
   same "printed page" as the copyright notice for easier
   identification within third-party archives.

Copyright [yyyy] [name of copyright owner]

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

## Public domain (CC0 1.0)

- tiny-keccak 2.0.2: dedicated to the public domain under
  [CC0 1.0](https://creativecommons.org/publicdomain/zero/1.0/), which asks for no notice.
