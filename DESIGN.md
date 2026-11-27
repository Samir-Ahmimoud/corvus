# Corvus ADE — Bohemian Design System Specification

> **Version:** 1.0 (`feat/bohemian-orca-ade`)
> **Targets:**
> - **Rust Desktop & Studio PWA (`corvus-desktop`)**: `crates/corvus-desktop/src/theme.rs`, `crates/corvus-desktop/src/studio_ui.html`, `crates/corvus-desktop/assets/corvus-logo.svg`
> - **Electron / React / Tailwind v4 (`corvus-orca`)**: `packages/renderer` CSS `@theme` tokens & workspace components

---

## 1. Artisanal Bohemian Design Philosophy

Corvus ADE is an Agentic Development Environment built for engineers orchestrating parallel git worktrees, live terminals, diff reviews, and Zero-Trust approval gates over long working sessions. Its visual language rejects sterile neon-blue SaaS darkness in favor of an **Artisanal Bohemian** craft aesthetic grounded in four principles:

1. **Warm Tactile Surfaces**
   Dark themes draw from roasted espresso, kiln-fired terracotta, and deep indigo velvet; light themes draw from handmade cotton parchment, botanical sage plaster, and sunlit ochre linen. Surfaces step gradually in warmth and value rather than jumping between pure `#000000` and `#ffffff`.
2. **Editorial Contrast**
   Refined editorial serif display headings (`Georgia`, `Liberation Serif`, `DejaVu Serif`) anchor workspace headers and empty states, paired with humanist sans UI copy (`Lato`, `Noto Sans`) and high-legibility tabular monospace (`JetBrains Mono`, `DejaVu Sans Mono`, `Noto Sans Mono`) for diffs, git refs, checkpoints, and PTY output.
3. **Unhurried Rhythm**
   Conversation streams use flat, edge-to-edge `.chat-turn` bands separated by subtle hairlines rather than cluttered floating boxes. Three spatial density levels (`Compact`, `Comfortable`, `Spacious`) adapt cleanly from dense multi-worktree fleet triage to unhurried architectural review.
4. **Zero-Trust Clarity**
   Sandbox boundaries, worktree isolation, approval prompts, and **Needs You** interruptions stand out through calm, unmistakable semantic tones—sage/eucalyptus for healthy execution, marigold/ochre for human gates, rust/crimson clay for blocked/failed actions, and plum/orchid for agent identity—without alarmist visual noise.

---

## 2. Token Architecture & Cross-Runtime Mapping

### 2.1 Rust `ThemePalette`, CSS Custom Properties, and Tailwind v4 Bridge

Every tonality defines 20 core color values covering all 18 fields of `ThemePalette` (`crates/corvus-desktop/src/theme.rs`) plus `bg_activity` and `accent_hover` used by `studio_ui.html` and Electron/Tailwind v4 (`corvus-orca`).

| Role | Rust `ThemePalette` Field | `studio_ui.html` CSS Var | Tailwind v4 `@theme` Token | Utility Example |
| --- | --- | --- | --- | --- |
| Primary Workspace Canvas | `bg_canvas` | `--bg-canvas` | `--color-canvas` | `bg-canvas` |
| Activity Rail / Titlebar | *(uses `bg_sidebar` / CSS)* | `--bg-activity` | `--color-activity` | `bg-activity` |
| Sidebar / Fleet Rail | `bg_sidebar` | `--bg-sidebar` | `--color-sidebar` | `bg-sidebar` |
| Card / Surface Panel | `bg_card` | `--bg-surface` | `--color-surface` | `bg-surface` |
| Elevated Popover / Hover | `bg_elevated` | `--bg-elevated` | `--color-elevated` | `bg-elevated` |
| Input / Code / Terminal | `bg_input` | `--bg-input` | `--color-input` | `bg-input` |
| Strong Border | `border` | `--border-strong` | `--color-border` | `border-border` |
| Subtle Divider Hairline | `border_subtle` | `--border-subtle` | `--color-border-subtle` | `border-border-subtle` |
| Primary Ink | `text_primary` | `--text-primary` | `--color-ink` | `text-ink` |
| Secondary Ink | `text_secondary` | `--text-secondary` | `--color-ink-secondary` | `text-ink-secondary` |
| Muted / Meta Ink | `text_muted` | `--text-muted` | `--color-ink-muted` | `text-ink-muted` |
| Primary Accent | `accent` | `--accent` | `--color-accent` | `text-accent`, `bg-accent` |
| Accent Hover | *(derived in egui)* | `--accent-hover` | `--color-accent-hover` | `hover:bg-accent-hover` |
| Soft Accent Tint | `accent_soft` | `--accent-soft` | `--color-accent-soft` | `bg-accent-soft` |
| Success Semantic | `success` | `--success` | `--color-success` | `text-success` |
| Warning / Needs-You | `warning` | `--warning` | `--color-warning` | `text-warning` |
| Danger / Error | `danger` | `--danger` | `--color-danger` | `text-danger` |
| Agent / Plum / Orchid | `magenta` | `--purple` | `--color-plum` | `text-plum` |
| User Turn / Bubble | `user_bubble` | `--user-bubble` | `--color-bubble-user` | `bg-bubble-user` |
| Assistant Turn / Bubble | `assistant_bubble` | `--assistant-bubble` | `--color-bubble-assistant` | `bg-bubble-assistant` |

### 2.2 `theme.rs` Perceived Brightness & Structural Invariants

The Rust test suite in `crates/corvus-desktop/src/theme.rs` enforces the following invariants on `ThemePreset::ALL`:

- **Perceived Brightness Formula**:
  `perceived_brightness(c) = 0.299 * R + 0.587 * G + 0.114 * B`
- **Dark Preset Constraint**: `bg_canvas` perceived brightness `< 60.0`
- **Light Preset Constraint**: `bg_canvas` perceived brightness `> 200.0`
- **Contrast & Distinctness Constraints**:
  - `palette.text_primary != palette.bg_canvas`
  - `palette.user_bubble != palette.assistant_bubble`
  - `palette.accent != palette.bg_card`
  - Every preset in `ThemePreset::ALL` has a unique `.label()`

All 6 Bohemian tonalities satisfy every invariant (see Section 8 for exact verified values).

---

## 3. Full 6-Tonality Color Matrix

### 3.1 Tonality 1 — Bohemian Espresso (`BohemianEspresso`, Default Dark)

> Deep roasted espresso with warm terracotta accents, sage validation, marigold prompts, and dusty plum agent marks.
> `bg_canvas` perceived brightness: **`19.15`** (`< 60.0` ✓)

| Semantic Token | Palette Name | Hex | Rust `Color32::from_rgb` | CSS Variable | Tailwind v4 Token |
| --- | --- | --- | --- | --- | --- |
| Canvas | Espresso Roast | `#17120f` | `Color32::from_rgb(23, 18, 15)` | `--bg-canvas` | `--color-canvas` |
| Activity | Dark Crema | `#120e0c` | `Color32::from_rgb(18, 14, 12)` | `--bg-activity` | `--color-activity` |
| Sidebar | Smoked Walnut | `#1d1713` | `Color32::from_rgb(29, 23, 19)` | `--bg-sidebar` | `--color-sidebar` |
| Card / Surface | Warm Umber | `#261f1a` | `Color32::from_rgb(38, 31, 26)` | `--bg-surface` | `--color-surface` |
| Elevated | Roasted Chestnut | `#322923` | `Color32::from_rgb(50, 41, 35)` | `--bg-elevated` | `--color-elevated` |
| Input | Deep Cacao | `#110d0b` | `Color32::from_rgb(17, 13, 11)` | `--bg-input` | `--color-input` |
| Border | Burnished Bark | `#4c3e35` | `Color32::from_rgb(76, 62, 53)` | `--border-strong` | `--color-border` |
| Border Subtle | Espresso Seam | `#382d26` | `Color32::from_rgb(56, 45, 38)` | `--border-subtle` | `--color-border-subtle` |
| Text Primary | Warm Parchment | `#f7eedc` | `Color32::from_rgb(247, 238, 220)` | `--text-primary` | `--color-ink` |
| Text Secondary | Oatmeal Linen | `#c8b8a4` | `Color32::from_rgb(200, 184, 164)` | `--text-secondary` | `--color-ink-secondary` |
| Text Muted | Driftwood Ash | `#8f7e6c` | `Color32::from_rgb(143, 126, 108)` | `--text-muted` | `--color-ink-muted` |
| Accent | Terracotta | `#d97248` | `Color32::from_rgb(217, 114, 72)` | `--accent` | `--color-accent` |
| Accent Hover | Sunlit Clay | `#e88960` | `Color32::from_rgb(232, 137, 96)` | `--accent-hover` | `--color-accent-hover` |
| Accent Soft | Kiln Wash | `#3d241b` | `Color32::from_rgb(61, 36, 27)` | `--accent-soft` | `--color-accent-soft` |
| Success | Sage | `#7aa874` | `Color32::from_rgb(122, 168, 116)` | `--success` | `--color-success` |
| Warning | Marigold | `#e5b24c` | `Color32::from_rgb(229, 178, 76)` | `--warning` | `--color-warning` |
| Danger | Rust | `#d45c52` | `Color32::from_rgb(212, 92, 82)` | `--danger` | `--color-danger` |
| Magenta / Agent | Plum | `#c2849a` | `Color32::from_rgb(194, 132, 154)` | `--purple` | `--color-plum` |
| User Bubble | Spiced Espresso | `#33221a` | `Color32::from_rgb(51, 34, 26)` | `--user-bubble` | `--color-bubble-user` |
| Assistant Bubble | Warm Umber | `#261f1a` | `Color32::from_rgb(38, 31, 26)` | `--assistant-bubble` | `--color-bubble-assistant` |

---

### 3.2 Tonality 2 — Bohemian Terracotta Dusk (`BohemianTerracottaDusk`, Dark)

> Sunset adobe clay paired with luminous saffron gold accents and warm cream typography.
> `bg_canvas` perceived brightness: **`22.65`** (`< 60.0` ✓)

| Semantic Token | Palette Name | Hex | Rust `Color32::from_rgb` | CSS Variable | Tailwind v4 Token |
| --- | --- | --- | --- | --- | --- |
| Canvas | Dusk Adobe | `#1e1411` | `Color32::from_rgb(30, 20, 17)` | `--bg-canvas` | `--color-canvas` |
| Activity | Charred Clay | `#170f0d` | `Color32::from_rgb(23, 15, 13)` | `--bg-activity` | `--color-activity` |
| Sidebar | Kiln Shadow | `#261915` | `Color32::from_rgb(38, 25, 21)` | `--bg-sidebar` | `--color-sidebar` |
| Card / Surface | Fired Sienna | `#30201b` | `Color32::from_rgb(48, 32, 27)` | `--bg-surface` | `--color-surface` |
| Elevated | Reddish Terracotta | `#3d2922` | `Color32::from_rgb(61, 41, 34)` | `--bg-elevated` | `--color-elevated` |
| Input | Hearth Embers | `#160e0c` | `Color32::from_rgb(22, 14, 12)` | `--bg-input` | `--color-input` |
| Border | Canyon Ridge | `#5e4036` | `Color32::from_rgb(94, 64, 54)` | `--border-strong` | `--color-border` |
| Border Subtle | Baked Brick Seam | `#452e27` | `Color32::from_rgb(69, 46, 39)` | `--border-subtle` | `--color-border-subtle` |
| Text Primary | Warm Ivory | `#fbf0e2` | `Color32::from_rgb(251, 240, 226)` | `--text-primary` | `--color-ink` |
| Text Secondary | Almond Silk | `#d4b8a6` | `Color32::from_rgb(212, 184, 166)` | `--text-secondary` | `--color-ink-secondary` |
| Text Muted | Weathered Clay | `#9c7e6e` | `Color32::from_rgb(156, 126, 110)` | `--text-muted` | `--color-ink-muted` |
| Accent | Saffron Gold | `#e8a845` | `Color32::from_rgb(232, 168, 69)` | `--accent` | `--color-accent` |
| Accent Hover | Honey Amber | `#f2be63` | `Color32::from_rgb(242, 190, 99)` | `--accent-hover` | `--color-accent-hover` |
| Accent Soft | Spiced Saffron | `#4a3119` | `Color32::from_rgb(74, 49, 25)` | `--accent-soft` | `--color-accent-soft` |
| Success | Olive | `#82ad70` | `Color32::from_rgb(130, 173, 112)` | `--success` | `--color-success` |
| Warning | Ochre | `#eab346` | `Color32::from_rgb(234, 179, 70)` | `--warning` | `--color-warning` |
| Danger | Crimson Clay | `#e06253` | `Color32::from_rgb(224, 98, 83)` | `--danger` | `--color-danger` |
| Magenta / Agent | Plum | `#d08da3` | `Color32::from_rgb(208, 141, 163)` | `--purple` | `--color-plum` |
| User Bubble | Roasted Paprika | `#41271e` | `Color32::from_rgb(65, 39, 30)` | `--user-bubble` | `--color-bubble-user` |
| Assistant Bubble | Fired Sienna | `#30201b` | `Color32::from_rgb(48, 32, 27)` | `--assistant-bubble` | `--color-bubble-assistant` |

---

### 3.3 Tonality 3 — Bohemian Velvet Indigo (`BohemianVelvetIndigo`, Dark)

> Midnight botanical dye indigo paired with antique brass, eucalyptus, and muted orchid.
> `bg_canvas` perceived brightness: **`21.55`** (`< 60.0` ✓)

| Semantic Token | Palette Name | Hex | Rust `Color32::from_rgb` | CSS Variable | Tailwind v4 Token |
| --- | --- | --- | --- | --- | --- |
| Canvas | Velvet Indigo | `#15141f` | `Color32::from_rgb(21, 20, 31)` | `--bg-canvas` | `--color-canvas` |
| Activity | Deep Dye Vat | `#100f18` | `Color32::from_rgb(16, 15, 24)` | `--bg-activity` | `--color-activity` |
| Sidebar | Twilight Plum | `#1b1a29` | `Color32::from_rgb(27, 26, 41)` | `--bg-sidebar` | `--color-sidebar` |
| Card / Surface | Indigo Linen | `#232134` | `Color32::from_rgb(35, 33, 52)` | `--bg-surface` | `--color-surface` |
| Elevated | Dusk Violet | `#2e2b42` | `Color32::from_rgb(46, 43, 66)` | `--bg-elevated` | `--color-elevated` |
| Input | Ink Well | `#0f0e17` | `Color32::from_rgb(15, 14, 23)` | `--bg-input` | `--color-input` |
| Border | Braided Thread | `#474263` | `Color32::from_rgb(71, 66, 99)` | `--border-strong` | `--color-border` |
| Border Subtle | Indigo Stitch | `#34304a` | `Color32::from_rgb(52, 48, 74)` | `--border-subtle` | `--color-border-subtle` |
| Text Primary | Cream Vellum | `#f4efe6` | `Color32::from_rgb(244, 239, 230)` | `--text-primary` | `--color-ink` |
| Text Secondary | Lavender Mist | `#beb6c9` | `Color32::from_rgb(190, 182, 201)` | `--text-secondary` | `--color-ink-secondary` |
| Text Muted | Slate Iris | `#88809c` | `Color32::from_rgb(136, 128, 156)` | `--text-muted` | `--color-ink-muted` |
| Accent | Antique Brass | `#d9a452` | `Color32::from_rgb(217, 164, 82)` | `--accent` | `--color-accent` |
| Accent Hover | Burnished Brass | `#e8ba6e` | `Color32::from_rgb(232, 186, 110)` | `--accent-hover` | `--color-accent-hover` |
| Accent Soft | Brass Patina | `#3c3224` | `Color32::from_rgb(60, 50, 36)` | `--accent-soft` | `--color-accent-soft` |
| Success | Eucalyptus | `#75b095` | `Color32::from_rgb(117, 176, 149)` | `--success` | `--color-success` |
| Warning | Amber | `#e6b55c` | `Color32::from_rgb(230, 181, 92)` | `--warning` | `--color-warning` |
| Danger | Rosewood | `#d96b75` | `Color32::from_rgb(217, 107, 117)` | `--danger` | `--color-danger` |
| Magenta / Agent | Orchid | `#c495d6` | `Color32::from_rgb(196, 149, 214)` | `--purple` | `--color-plum` |
| User Bubble | Royal Indigo | `#2f2842` | `Color32::from_rgb(47, 40, 66)` | `--user-bubble` | `--color-bubble-user` |
| Assistant Bubble | Indigo Linen | `#232134` | `Color32::from_rgb(35, 33, 52)` | `--assistant-bubble` | `--color-bubble-assistant` |

---

### 3.4 Tonality 4 — Bohemian Parchment (`BohemianParchment`, Default Light)

> Hand-pressed cream paper, dark walnut ink, terracotta kiln accents, and forest sage status.
> `bg_canvas` perceived brightness: **`240.50`** (`> 200.0` ✓)

| Semantic Token | Palette Name | Hex | Rust `Color32::from_rgb` | CSS Variable | Tailwind v4 Token |
| --- | --- | --- | --- | --- | --- |
| Canvas | Cotton Parchment | `#f7f0e2` | `Color32::from_rgb(247, 240, 226)` | `--bg-canvas` | `--color-canvas` |
| Activity | Aged Manila | `#ebe1ce` | `Color32::from_rgb(235, 225, 206)` | `--bg-activity` | `--color-activity` |
| Sidebar | Warm Folio | `#f0e7d5` | `Color32::from_rgb(240, 231, 213)` | `--bg-sidebar` | `--color-sidebar` |
| Card / Surface | Deckle Cream | `#fffcf5` | `Color32::from_rgb(255, 252, 245)` | `--bg-surface` | `--color-surface` |
| Elevated | Wheat Stone | `#eadfc9` | `Color32::from_rgb(234, 223, 201)` | `--bg-elevated` | `--color-elevated` |
| Input | Bright Vellum | `#fffdf8` | `Color32::from_rgb(255, 253, 248)` | `--bg-input` | `--color-input` |
| Border | Kraft Twine | `#d4c2a8` | `Color32::from_rgb(212, 194, 168)` | `--border-strong` | `--color-border` |
| Border Subtle | Flax Rule | `#e5d7c1` | `Color32::from_rgb(229, 215, 193)` | `--border-subtle` | `--color-border-subtle` |
| Text Primary | Walnut Ink | `#241b15` | `Color32::from_rgb(36, 27, 21)` | `--text-primary` | `--color-ink` |
| Text Secondary | Sepia Umber | `#5d4d40` | `Color32::from_rgb(93, 77, 64)` | `--text-secondary` | `--color-ink-secondary` |
| Text Muted | Dried Reed | `#8a7766` | `Color32::from_rgb(138, 119, 102)` | `--text-muted` | `--color-ink-muted` |
| Accent | Terracotta | `#b84a27` | `Color32::from_rgb(184, 74, 39)` | `--accent` | `--color-accent` |
| Accent Hover | Fired Rust | `#9a3b1d` | `Color32::from_rgb(154, 59, 29)` | `--accent-hover` | `--color-accent-hover` |
| Accent Soft | Peach Blush | `#f5dfd3` | `Color32::from_rgb(245, 223, 211)` | `--accent-soft` | `--color-accent-soft` |
| Success | Forest | `#3b6e4c` | `Color32::from_rgb(59, 110, 76)` | `--success` | `--color-success` |
| Warning | Ochre | `#b07814` | `Color32::from_rgb(176, 120, 20)` | `--warning` | `--color-warning` |
| Danger | Rust | `#b33a32` | `Color32::from_rgb(179, 58, 50)` | `--danger` | `--color-danger` |
| Magenta / Agent | Plum | `#874363` | `Color32::from_rgb(135, 67, 99)` | `--purple` | `--color-plum` |
| User Bubble | Apricot Wash | `#f4e5d2` | `Color32::from_rgb(244, 229, 210)` | `--user-bubble` | `--color-bubble-user` |
| Assistant Bubble | Deckle Cream | `#fffcf5` | `Color32::from_rgb(255, 252, 245)` | `--assistant-bubble` | `--color-bubble-assistant` |

---

### 3.5 Tonality 5 — Bohemian Sage Studio (`BohemianSageStudio`, Light)

> Sunlit botanical plaster with deep moss ink, olive studio accents, and mulberry highlights.
> `bg_canvas` perceived brightness: **`238.89`** (`> 200.0` ✓)

| Semantic Token | Palette Name | Hex | Rust `Color32::from_rgb` | CSS Variable | Tailwind v4 Token |
| --- | --- | --- | --- | --- | --- |
| Canvas | Sage Plaster | `#edf1e9` | `Color32::from_rgb(237, 241, 233)` | `--bg-canvas` | `--color-canvas` |
| Activity | Lichen Stone | `#dfe6d9` | `Color32::from_rgb(223, 230, 217)` | `--bg-activity` | `--color-activity` |
| Sidebar | Celadon Mist | `#e5ece0` | `Color32::from_rgb(229, 236, 224)` | `--bg-sidebar` | `--color-sidebar` |
| Card / Surface | Herbal White | `#fafcf8` | `Color32::from_rgb(250, 252, 248)` | `--bg-surface` | `--color-surface` |
| Elevated | Pressed Rosemary | `#dce5d5` | `Color32::from_rgb(220, 229, 213)` | `--bg-elevated` | `--color-elevated` |
| Input | Pure Chalk | `#ffffff` | `Color32::from_rgb(255, 255, 255)` | `--bg-input` | `--color-input` |
| Border | Dried Bay Leaf | `#bfc9b6` | `Color32::from_rgb(191, 201, 182)` | `--border-strong` | `--color-border` |
| Border Subtle | Soft Lichen Rule | `#d5ded0` | `Color32::from_rgb(213, 222, 208)` | `--border-subtle` | `--color-border-subtle` |
| Text Primary | Deep Pine Ink | `#1e261f` | `Color32::from_rgb(30, 38, 31)` | `--text-primary` | `--color-ink` |
| Text Secondary | Thyme Charcoal | `#4a594c` | `Color32::from_rgb(74, 89, 76)` | `--text-secondary` | `--color-ink-secondary` |
| Text Muted | Sage Dust | `#748476` | `Color32::from_rgb(116, 132, 118)` | `--text-muted` | `--color-ink-muted` |
| Accent | Botanical Olive | `#476b4b` | `Color32::from_rgb(71, 107, 75)` | `--accent` | `--color-accent` |
| Accent Hover | Deep Cypress | `#36553a` | `Color32::from_rgb(54, 85, 58)` | `--accent-hover` | `--color-accent-hover` |
| Accent Soft | Mint Herb Wash | `#d8e6d7` | `Color32::from_rgb(216, 230, 215)` | `--accent-soft` | `--color-accent-soft` |
| Success | Moss | `#2f7048` | `Color32::from_rgb(47, 112, 72)` | `--success` | `--color-success` |
| Warning | Honey | `#a8741a` | `Color32::from_rgb(168, 116, 26)` | `--warning` | `--color-warning` |
| Danger | Terracotta | `#b44634` | `Color32::from_rgb(180, 70, 52)` | `--danger` | `--color-danger` |
| Magenta / Agent | Berry | `#834c6c` | `Color32::from_rgb(131, 76, 108)` | `--purple` | `--color-plum` |
| User Bubble | Verbena Tint | `#e2ebdc` | `Color32::from_rgb(226, 235, 220)` | `--user-bubble` | `--color-bubble-user` |
| Assistant Bubble | Herbal White | `#fafcf8` | `Color32::from_rgb(250, 252, 248)` | `--assistant-bubble` | `--color-bubble-assistant` |

---

### 3.6 Tonality 6 — Bohemian Ochre Sun (`BohemianOchreSun`, Light)

> Mediterranean sunlit ochre sandstone paired with burnt copper accents and deep umber ink.
> `bg_canvas` perceived brightness: **`235.44`** (`> 200.0` ✓)

| Semantic Token | Palette Name | Hex | Rust `Color32::from_rgb` | CSS Variable | Tailwind v4 Token |
| --- | --- | --- | --- | --- | --- |
| Canvas | Sunlit Ochre | `#f6ebd2` | `Color32::from_rgb(246, 235, 210)` | `--bg-canvas` | `--color-canvas` |
| Activity | Sand Travertine | `#e9d8b5` | `Color32::from_rgb(233, 216, 181)` | `--bg-activity` | `--color-activity` |
| Sidebar | Golden Straw | `#efe1c2` | `Color32::from_rgb(239, 225, 194)` | `--bg-sidebar` | `--color-sidebar` |
| Card / Surface | Sun Ivory | `#fffbf0` | `Color32::from_rgb(255, 251, 240)` | `--bg-surface` | `--color-surface` |
| Elevated | Baked Limestone | `#e8d7b3` | `Color32::from_rgb(232, 215, 179)` | `--bg-elevated` | `--color-elevated` |
| Input | Warm Alabaster | `#fffdf6` | `Color32::from_rgb(255, 253, 246)` | `--bg-input` | `--color-input` |
| Border | Raffia Cord | `#d1ba8f` | `Color32::from_rgb(209, 186, 143)` | `--border-strong` | `--color-border` |
| Border Subtle | Saffron Linen Rule | `#e3d0ab` | `Color32::from_rgb(227, 208, 171)` | `--border-subtle` | `--color-border-subtle` |
| Text Primary | Roasted Umber | `#2b2013` | `Color32::from_rgb(43, 32, 19)` | `--text-primary` | `--color-ink` |
| Text Secondary | Chestnut Ink | `#634e35` | `Color32::from_rgb(99, 78, 53)` | `--text-secondary` | `--color-ink-secondary` |
| Text Muted | Faded Flax | `#8f785b` | `Color32::from_rgb(143, 120, 91)` | `--text-muted` | `--color-ink-muted` |
| Accent | Burnt Copper | `#b3541e` | `Color32::from_rgb(179, 84, 30)` | `--accent` | `--color-accent` |
| Accent Hover | Deep Bronze | `#924113` | `Color32::from_rgb(146, 65, 19)` | `--accent-hover` | `--color-accent-hover` |
| Accent Soft | Apricot Glaze | `#f3dec5` | `Color32::from_rgb(243, 222, 197)` | `--accent-soft` | `--color-accent-soft` |
| Success | Sage | `#3c6e47` | `Color32::from_rgb(60, 110, 71)` | `--success` | `--color-success` |
| Warning | Marigold | `#a66f0c` | `Color32::from_rgb(166, 111, 12)` | `--warning` | `--color-warning` |
| Danger | Brick | `#b3392e` | `Color32::from_rgb(179, 57, 46)` | `--danger` | `--color-danger` |
| Magenta / Agent | Plum | `#82425c` | `Color32::from_rgb(130, 66, 92)` | `--purple` | `--color-plum` |
| User Bubble | Honeyed Sand | `#f2e2c4` | `Color32::from_rgb(242, 226, 196)` | `--user-bubble` | `--color-bubble-user` |
| Assistant Bubble | Sun Ivory | `#fffbf0` | `Color32::from_rgb(255, 251, 240)` | `--assistant-bubble` | `--color-bubble-assistant` |

---

### 3.7 Tailwind v4 `@theme` & CSS Custom Property Reference (`corvus-orca` / `studio_ui.html`)

```css
@theme {
  --color-canvas: var(--bg-canvas);
  --color-activity: var(--bg-activity);
  --color-sidebar: var(--bg-sidebar);
  --color-surface: var(--bg-surface);
  --color-elevated: var(--bg-elevated);
  --color-input: var(--bg-input);
  --color-border: var(--border-strong);
  --color-border-subtle: var(--border-subtle);
  --color-ink: var(--text-primary);
  --color-ink-secondary: var(--text-secondary);
  --color-ink-muted: var(--text-muted);
  --color-accent: var(--accent);
  --color-accent-hover: var(--accent-hover);
  --color-accent-soft: var(--accent-soft);
  --color-success: var(--success);
  --color-warning: var(--warning);
  --color-danger: var(--danger);
  --color-plum: var(--purple);
  --color-bubble-user: var(--user-bubble);
  --color-bubble-assistant: var(--assistant-bubble);

  --font-display: "Georgia", "Liberation Serif", "DejaVu Serif", serif;
  --font-sans: "Lato", "Noto Sans", "DejaVu Sans", "Liberation Sans", system-ui, sans-serif;
  --font-mono: "JetBrains Mono", "DejaVu Sans Mono", "Noto Sans Mono", "Liberation Mono", monospace;

  --radius-sm: 6px;
  --radius-md: 10px;
  --radius-lg: 14px;
  --radius-pill: 999px;
}
```

And derived CSS glass/semantic helper tokens per theme:
- `--accent-border: color-mix(in srgb, var(--accent) 44%, transparent);`
- `--success-soft: color-mix(in srgb, var(--success) 15%, transparent);`
- `--warning-soft: color-mix(in srgb, var(--warning) 16%, transparent);`
- `--danger-soft: color-mix(in srgb, var(--danger) 15%, transparent);`
- `--purple-soft: color-mix(in srgb, var(--purple) 15%, transparent);`
- `--bg-glass: color-mix(in srgb, var(--bg-surface) 88%, transparent);`

---

## 4. Typography System

### 4.1 Font Stacks

All stacks operate fully offline using system-installed TTF families (matching `UiFontPreset` and `MonoFontPreset` in `crates/corvus-desktop/src/theme.rs`):

| Role | CSS Variable / Tailwind Token | Font Stack | Use Cases |
| --- | --- | --- | --- |
| **Display Serif** | `--font-display` / `font-display` | `"Georgia", "Liberation Serif", "DejaVu Serif", "Noto Serif", serif` | Empty-state hero titles, editorial section headers, welcome crest header, PR summary title |
| **UI Sans** | `--font-sans` / `font-sans` | `"Lato", "Noto Sans", "DejaVu Sans", "Liberation Sans", system-ui, sans-serif` | Navigation, worktree cards, chat prose, labels, buttons, modals |
| **Code Mono** | `--font-mono` / `font-mono` | `"JetBrains Mono", "DejaVu Sans Mono", "Noto Sans Mono", "Liberation Mono", monospace` | Code blocks, diffs, terminal PTY, git branches, SHA commits, shortcut keycaps |

### 4.2 Type Scale & Line-Heights

`AppearanceSettings` in `theme.rs` defaults to `ui_font_size = 14.5` (clamped `11.0..=22.0`) and `code_font_size = 13.5` (clamped `10.0..=22.0`).

| Token | Web / Electron Size | `egui` Mapping | Line-Height | Weight | Tracking / Notes |
| --- | --- | --- | --- | --- | --- |
| `text-hero` | `24px` (`1.5rem`) | `Heading` (`ui + 4..8`) | `1.22` | `600` | Display Serif, `-0.02em` |
| `text-heading` | `18px` (`1.125rem`) | `TextStyle::Heading` (`ui_size + 4.0`) | `1.30` | `600` | Display Serif or SemiBold UI Sans |
| `text-title` | `15px` (`0.9375rem`) | `Body` strong | `1.38` | `600` | Card & inspector headers |
| `text-body` | `14px`–`14.5px` (`0.9rem`) | `TextStyle::Body` (`ui_font_size`) | `1.50` UI / `1.58` prose | `400` | Default UI and `.turn-body` prose |
| `text-code` | `13px`–`13.5px` (`0.82rem`) | `TextStyle::Monospace` (`code_font_size`) | `1.50` | `400` | Diffs, code blocks, `tabular-nums` |
| `text-meta` | `12px` (`0.75rem`) | `TextStyle::Small` (`(ui_size - 2.0).max(10.0)`) | `1.35` | `500` | Timestamps, pill badges, keycaps |

---

## 5. Organic Shape, Borders, Shadows & Density

### 5.1 Organic Radii

| Token | Value | Application |
| --- | --- | --- |
| `--radius-sm` | `6px` | Inputs, code blocks, inline keycaps, role badges, diff line highlights, icon buttons |
| `--radius-md` | `10px` | Cards, panels, dropdown menus, worktree rows, tool-call cards |
| `--radius-lg` | `14px` | Modals, Command Palette, welcome hero card, composer dock, Corvus emblem tile (`rx="14"`) |
| `--radius-pill` | `999px` | Status pills, Needs-You count chips, filter toggles, scrollbar thumbs |

### 5.2 Hairline Borders & Diffused Warm Shadows

- **Hairline Borders**: Always `1px solid` (`1.0` logical px in `egui`). Use `--border-subtle` for resting dividers, `.chat-turn` separators, and sidebar splits; step up to `--border-strong` for interactive inputs, code frames, and active cards; use `1.5px`–`2px` `--accent` stroke for active focus rings and `.chat-turn.user` left rails.
- **Diffused Warm Shadows**:
  - **Dark tonalities**: `--shadow-elevated: 0 14px 36px rgba(10, 6, 4, 0.46), 0 2px 8px rgba(10, 6, 4, 0.28);`
  - **Light tonalities**: `--shadow-elevated: 0 12px 30px rgba(36, 27, 21, 0.09), 0 2px 8px rgba(36, 27, 21, 0.05);`
  - **Native `egui` surfaces**: Keep `Shadow::NONE` on flat cards/frames and distinguish depth via `bg_canvas` → `bg_sidebar` → `bg_card` → `bg_elevated` steps plus `1px` warm borders.

### 5.3 Three Density Levels (`LayoutDensity`)

| Density | `item_gap` (Rust / CSS) | `card_pad` (Rust / CSS) | `.chat-turn` Padding | Fleet Row Height | Recommended Context |
| --- | --- | --- | --- | --- | --- |
| `Compact` | `4px` / `6px` | `8px` / `8px` | `10px 14px` | `26px` | High-density fleet monitoring, multi-worktree logs |
| `Comfortable` *(Default)* | `8px` / `9px` | `12px` / `12px` | `14px 16px` | `32px` | Everyday coding, chat, diff review |
| `Spacious` | `12px` / `13px` | `16px` / `18px` | `18px 22px` | `38px` | Long-form architecture, editorial prose, large displays |

---

## 6. ADE UX & Component Guidelines

### 6.1 Flat `.chat-turn` Conversation Stream

- Messages render as full-bleed editorial `.chat-turn` bands inside a vertical flex column (`gap: 0`), separated by `1px solid var(--border-subtle)` bottom borders—**never** isolated rounded chat bubbles (`.msg-card` is prohibited in web/Electron).
- **User turn (`.chat-turn.user`)**: Subtle warm wash (`color-mix(in srgb, var(--user-bubble) 72%, transparent)`) with a `2px solid var(--accent)` left rail and accent-tinted role badge.
- **Assistant turn (`.chat-turn.assistant`)**: Clean canvas/surface ground, Corvus Raven crest or plum/orchid (`--purple`) role badge, `28px` body indent aligning prose cleanly beneath the author line.
- **System / Zero-Trust turn (`.chat-turn.system`)**: `2px solid var(--warning)` left rail with `color-mix(in srgb, var(--warning) 8%, transparent)` wash for sandbox policy, worktree checkpoint, and approval audit entries.
- *Rust note*: `ThemePalette` retains `user_bubble` and `assistant_bubble` fields so `egui` native views (`bubble_frame`) and CSS `.chat-turn` derive from the same single source of truth.

### 6.2 Worktree Fleet & Needs-You Queue

- **Worktree Fleet Sidebar**: Displays isolated git worktrees (`main` + agent worktree branches) with branch pill in `--font-mono`, changed-file badge (`+A / -D`), and live status dot:
  - Running / Active: `--success`
  - Idle / Waiting on Queue: `--text-muted`
  - **Needs You** (approval gate, conflict, question): `--warning`
  - Blocked / Failed: `--danger`
- **Needs-You Queue**: Pinned at the top of the sidebar and surfaced in the topbar as a warm pill badge (`--warning-soft` fill, `--warning` border). Clicking any queued item focuses that worktree's active turn or approval sheet in one click without losing open editors.

### 6.3 Seamless Chat ↔ Terminal Switch

- The primary workspace header exposes a tactile segmented toggle (**Chat** | **Terminal**, keyboard shortcut `⌘J` / `Ctrl+J` or `⌘\` / `Ctrl+\`) bound to the currently selected worktree.
- **Terminal Surface**: Uses `--bg-input` for maximum ANSI legibility, `--font-mono`, and `1.42` line-height, while preserving PTY scrollback when switching back to Chat.
- **Split Option**: Wide viewports (`≥ 1180px`) may dock the terminal in the bottom panel (`--bottom-h`) while keeping `.chat-turn` active above.

### 6.4 Diff Review + AI Commit / PR Draft

- **Unified & Side-by-Side Diff**:
  - Additions: `background: color-mix(in srgb, var(--success) 13%, transparent); border-left: 2px solid var(--success);`
  - Deletions: `background: color-mix(in srgb, var(--danger) 13%, transparent); border-left: 2px solid var(--danger);`
  - Hunk Headers (`@@ ... @@`): `background: var(--accent-soft); color: var(--accent); font-weight: 600;`
  - Line Numbers: `--text-muted`, `--font-mono`, `font-variant-numeric: tabular-nums`, non-selectable gutter.
- **Inline Annotations & AI Commit / PR Draft**:
  - Review comments attach directly to diff lines inside `--bg-elevated` cards (`--radius-md`).
  - The **Commit / PR Draft** drawer sits adjacent to staged/unstaged file counts (`--bg-surface`, `--border-strong`), showing generated title, editorial bullet summary, branch diff stat, and explicit confirmation button (never auto-pushing).

### 6.5 Command Palette (`⌘K` / `Ctrl+K`)

- Centered modal overlay (`max-width: 580px`, `--radius-lg: 14px`, `--bg-elevated`, `--border-strong`, `--shadow-elevated`) over a warm translucent scrim (`rgba(16, 12, 10, 0.55)` dark / `rgba(36, 27, 21, 0.28)` light).
- Supports instant switching of **Worktrees**, **6 Bohemian Themes**, **3 Density Levels**, **Chat ↔ Terminal**, **Diff View**, and **Design Mode**, displaying keyboard shortcuts in monospace `--bg-input` keycaps (`--radius-sm`).

### 6.6 Design Mode (CDP & Visual Inspector)

- Dedicated workspace tab/inspector for live browser/Electron preview and Chrome DevTools Protocol (CDP) inspection.
- Uses `--accent` (`2px` dashed/solid) bounding highlights and warm plum (`--purple`) spacing overlays.
- Displays Zero-Trust origin & permission banner whenever CDP attaches to a local preview port, plus quick viewport presets (`Desktop 1440`, `Laptop 1280`, `Tablet 768`, `Mobile 390`).

---

## 7. Bohemian Corvus Raven Brand Specification

**Canonical Asset:** [`crates/corvus-desktop/assets/corvus-logo.svg`](crates/corvus-desktop/assets/corvus-logo.svg)

### 7.1 Anatomy & Exact Palette

- **Canvas**: `viewBox="0 0 64 64"`, self-contained inline SVG with **zero external references** (safe for `include_str!`, offline Electron bundles, PWA `/icon.svg`, and `egui` / `resvg` rasterization).
- **Tile Frame**: Rounded square (`x="2" y="2" width="60" height="60" rx="14"`) in warm roasted espresso gradient (`#241b16` → `#1c1512` → `#120d0b`) bordered by a `1.5px` antique-brass stroke (`#d9a452` at `0.52` opacity) and subtle inner cream bevel (`#f7eedc` at `0.06`).
- **Solar Crescent Halo**: A geometric waxing crescent tilted `+14°` behind the raven's crown and shoulder in a saffron-ochre to terracotta gradient (`#e5b24c` → `#d97248` → `#b84a27`), paired with a subtle dashed antique-brass orbital hairline (`#d9a452` at `0.18`).
- **Editorial Raven Silhouette**: Right-facing geometric corvid:
  - **Head, Breast & Swept Tail**: Warm parchment cream gradient (`#fdf7ea` → `#f7eedc` → `#dfd0b6`) for unmistakable legibility against the `#1c1512` tile at every DPI.
  - **Folded Wing (`#corvus-wing` / `#corvus-sheen`)**: Layered terracotta (`#e88960` → `#d97248` → `#9f4321`) with an antique-gold wing crest highlight (`#e5b24c`).
  - **Sculpted Beak & Eye**: Antique-gold upper bill (`#f2be63` → `#d9a452`), terracotta lower mandible (`#d97248`), and espresso eye (`#1c1512`) with an antique-gold glint (`#e5b24c`).

### 7.2 Scaling, Compatibility & Clearspace Rules

- **Test Compatibility**: Preserves `#corvus-bg`, `#corvus-wing`, and `#corvus-sheen` element IDs required by `crates/corvus-desktop/src/web.rs` SVG endpoint tests.
- **Scale Range**: Verified for clean legibility from `16×16` (favicon / `.role-badge` / `17×17` assistant icon), `20×20`–`22×22` (`.brand-logo-svg` topbar), `48×48` (welcome crest), `64×64` (native emblem), up to `512×512` / `1024×1024` (PWA & desktop app bundle icon).
- **Clearspace**: Maintain at least `12.5%` (`8px` on a `64px` tile) clear margin around the outer stroke when placing the emblem alongside wordmarks.

---

## 8. WCAG AA Contrast & Accessibility Contract

### 8.1 Verified Contrast Ratios (WCAG 2.1 Relative Luminance)

| Tonality | `bg_canvas` PB* | `text_primary` vs Canvas / Card | `text_secondary` vs Canvas / Card | `accent` vs Canvas / Card | `success` vs Canvas | `danger` vs Canvas | `plum` vs Canvas |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **Bohemian Espresso** | `19.15` | `16.12:1` / `14.09:1` | `9.60:1` / `8.39:1` | `5.71:1` / `4.99:1` | `6.80:1` | `4.83:1` | `6.25:1` |
| **Terracotta Dusk** | `22.65` | `16.04:1` / `13.84:1` | `9.63:1` / `8.31:1` | `8.70:1` / `7.51:1` | `7.01:1` | `5.19:1` | `6.89:1` |
| **Velvet Indigo** | `21.55` | `15.92:1` / `13.70:1` | `9.31:1` / `8.01:1` | `8.15:1` / `7.01:1` | `7.29:1` | `5.48:1` | `7.48:1` |
| **Bohemian Parchment** | `240.50` | `14.90:1` / `16.49:1` | `7.12:1` / `7.88:1` | `4.58:1` / `5.06:1` | `5.26:1` | `5.19:1` | `6.15:1` |
| **Sage Studio** | `238.89` | `13.58:1` / `15.05:1` | `6.50:1` / `7.20:1` | `5.29:1` / `5.86:1` | `5.20:1` | `4.75:1` | `5.71:1` |
| **Ochre Sun** | `235.44` | `13.45:1` / `15.40:1` | `6.64:1` / `7.60:1` | `4.22:1` / `4.83:1` | `5.05:1` | `5.01:1` | `6.15:1` |

\* `PB` = `0.299*R + 0.587*G + 0.114*B` (Dark `< 60.0`, Light `> 200.0`).

### 8.2 Implementation Guardrails for AA Compliance

1. **Solid Accent Button Foreground (`contrasting_fg`)**:
   - In the three **dark** tonalities, accents are luminous (`#d97248` PB `140.0`, `#e8a845` PB `175.9`, `#d9a452` PB `170.5`). Solid accent buttons **MUST** use dark espresso ink (`#17120f`, achieving `5.71:1`, `8.96:1`, and `8.30:1` contrast) instead of white (`3.26:1`, `2.08:1`, `2.24:1`).
   - In the three **light** tonalities (`#b84a27` PB `102.9`, `#476b4b` PB `92.6`, `#b3541e` PB `106.3`), solid accent buttons **MUST** use bright ivory/white (`#fffcf5` / `#ffffff`, achieving `5.00:1`–`6.05:1`).
   - *Rust `theme.rs` guidance*: Lower the `contrasting_fg` luminance threshold from `160.0` to `130.0` so `BohemianEspresso` terracotta buttons automatically select dark ink.
2. **Muted & Warning Text on Light Surfaces**:
   - Bare `text_muted` (`3.46:1–3.77:1` on light canvases) and bare `warning` (`3.34:1–3.62:1` on light canvases) are reserved for non-text icons, disabled placeholders, or `≥ 18px` display labels. For readable `12px–14px` warning copy on light themes, render inside `--warning-soft` pills or use `--text-primary` / darkened ochre ink (`#7c520a` ≥ `5.6:1`).
3. **Interactive Focus & Reduced Motion**:
   - All focusable controls show an unmistakable `2px solid var(--accent)` focus ring with `2px` offset (`:focus-visible`).
   - Transitions use `130ms cubic-bezier(0.16, 1, 0.3, 1)` and are disabled under `@media (prefers-reduced-motion: reduce)`.
