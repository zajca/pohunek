---
kind: changed
---
A runtime package whose id is inside the official `pohunek.` namespace installs only from the signed release catalog or the signed official plugin index. An explicit digest install (`--sha256`) and a linked developer directory (`plugin link`) of such an id are refused with the new `package_id_reserved` error before anything is written, a context or commands package without a runtime included, and a dry run too. The plugin kit's isolated `smoke` and `prove` roots keep testing an unadmitted `pohunek.*` archive through their own throwaway anchor, read only from beside their own daemon copy. A record installed before the rule keeps serving. ([#1659](https://github.com/zajca/pohunek/issues/1659))
