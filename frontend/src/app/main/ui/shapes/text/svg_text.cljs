;; This Source Code Form is subject to the terms of the Mozilla Public
;; License, v. 2.0. If a copy of the MPL was not distributed with this
;; file, You can obtain one at http://mozilla.org/MPL/2.0/.
;;
;; Copyright (c) KALEIDOS INC Sucursal en España SL

(ns app.main.ui.shapes.text.svg-text
  (:require
   [app.common.data :as d]
   [app.common.data.macros :as dm]
   [app.common.geom.shapes :as gsh]
   [app.config :as cf]
   [app.main.ui.context :as muc]
   [app.main.ui.shapes.attrs :as attrs]
   [app.main.ui.shapes.custom-stroke :refer [shape-custom-strokes]]
   [app.main.ui.shapes.fills :as fills]
   [app.main.ui.shapes.gradients :as grad]
   [app.main.ui.shapes.text.styles :as sts]
   [app.util.object :as obj]
   [rumext.v2 :as mf]))

(def fill-attrs [:fill-color :fill-color-gradient :fill-opacity])

(def ^:private ruby-font-scale 0.5)

(def ^:private emphasis-font-scale 0.5)

(def ^:private warichu-font-scale 0.5)

;; Kinsoku classes for the warichu sub-line split (same characters the
;; renderer's kinsoku module suppresses at line boundaries).
(def ^:private warichu-forbidden-at-start
  (str "、。，．）」』］】〕〉》’”！？；：ー"
       "ぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮヵヶ"
       "々ゝゞヽヾ・"))

(def ^:private warichu-forbidden-at-end "（「『［【〔〈《‘“")

(defn- warichu-split-chars
  "Char index where a warichu run splits into its two sub-lines: the
  balanced midpoint (first sub-line longer), nudged forward then backward
  so the second sub-line does not start with a line-start-prohibited
  character and the first does not end with a line-end-prohibited one.
  Mirrors the renderer's `warichu_split_chars`."
  [text]
  (let [n      (count text)
        mid    (js/Math.ceil (/ n 2))
        valid? (fn [split]
                 (and (>= split 1)
                      (< split n)
                      (not (.includes warichu-forbidden-at-start (.charAt text split)))
                      (not (.includes warichu-forbidden-at-end (.charAt text (dec split))))))]
    (if (valid? mid)
      mid
      (or (->> (range 1 n)
               (some (fn [distance]
                       (cond
                         (valid? (+ mid distance)) (+ mid distance)
                         (and (> mid distance) (valid? (- mid distance))) (- mid distance)))))
          mid))))

;; CSS `text-emphasis-style` character mapping (same glyphs the canvas
;; renderer shapes for each mark style).
(def ^:private emphasis-mark-chars
  {"filled-dot"     "•"
   "open-dot"       "◦"
   "filled-circle"  "●"
   "open-circle"    "○"
   "filled-sesame"  "﹅"
   "open-sesame"    "﹆"})

(defn- emphasis-marks-text
  "One mark per base character, keeping a space over whitespace characters
  so the marks stay aligned with their base column slots."
  [text mark]
  (->> text
       (map (fn [c] (if (re-matches #"\s" c) " " mark)))
       (apply str)))

(defn- add-font-features!
  [style font-features]
  (cond-> style
    (and (string? font-features)
         (not= "none" font-features)
         (pos? (alength font-features)))
    (obj/set! "fontFeatureSettings" (dm/str "\"" font-features "\""))))

(defn set-white-fill
  [shape]
  (let [update-color
        (fn [data]
          (-> data
              (dissoc :fill-color :fill-opacity :fill-color-gradient)
              (assoc :fills [{:fill-color "#FFFFFF" :fill-opacity 1}])))]
    (-> shape
        (d/update-when :position-data #(mapv update-color %))
        (assoc :stroke-color "#FFFFFF" :stroke-opacity 1))))

(mf/defc text-shape
  {::mf/wrap-props false
   ::mf/wrap [mf/memo]}
  [props]

  (let [render-id (mf/use-ctx muc/render-id)
        shape (obj/get props "shape")
        shape (cond-> shape (:is-mask? shape) set-white-fill)

        {:keys [x y width height position-data]} shape

        transform (gsh/transform-str shape)

        ;; These position attributes are not really necessary but they are convenient for for the export
        group-props (-> #js {:transform transform
                             :className "text-container"
                             :x x
                             :y y
                             :width width
                             :height height}
                        (attrs/add-fill-props! shape render-id)
                        (attrs/add-border-props! shape))
        get-gradient-id
        (fn [index]
          (str render-id "-" (:id shape) "-" index))]

    [:*
     ;; Definition of gradients for partial elements
     (when (d/seek :fill-color-gradient position-data)
       [:defs
        (for [[index data] (d/enumerate position-data)]
          (when (some? (:fill-color-gradient data))
            (let [id (dm/str "fill-color-gradient-" (get-gradient-id index))]
              [:& grad/gradient {:id id
                                 :key id
                                 :attr :fill-color-gradient
                                 :shape data}])))])

     [:> :g group-props
      (for [[index data] (d/enumerate position-data)]
        (let [rtl? (= "rtl" (:direction data))
              vertical? (= "vertical-rl" (:writing-mode data))
              ruby (:ruby data)
              ruby? (and vertical? (string? ruby) (seq ruby))
              emphasis-mark (get emphasis-mark-chars (:text-emphasis data))
              emphasis? (and vertical? (some? emphasis-mark))
              warichu? (and vertical?
                            (= "warichu" (:warichu data))
                            (string? (:text data))
                            (>= (count (:text data)) 2))
              font-features (:font-features data)

              browser-props
              (cond
                (and (not vertical?) (cf/check-browser? :safari))
                #js {:dominantBaseline "hanging"
                     :dy "0.2em"
                     :y (- (:y data) (:height data))})

              base-style (add-font-features!
                          #js {:fontFamily (:font-family data)
                               :fontSize (:font-size data)
                               :fontWeight (:font-weight data)
                               :textTransform (:text-transform data)
                               :textDecoration (:text-decoration data)
                               :textCombineUpright (sts/css-text-combine-upright
                                                    (:text-combine-upright data))
                               :letterSpacing (:letter-spacing data)
                               :fontStyle (:font-style data)
                               :direction (:direction data)
                               :whiteSpace "pre"}
                          font-features)

              font-size (js/parseFloat (:font-size data))
              ruby-font-size-num (if (js/isNaN font-size)
                                   0
                                   (* font-size ruby-font-scale))
              ruby-font-size (when (pos? ruby-font-size-num)
                               (dm/str ruby-font-size-num "px"))
              ruby-style (add-font-features!
                          #js {:fontFamily (:font-family data)
                               :fontSize ruby-font-size
                               :fontWeight (:font-weight data)
                               :fontStyle (:font-style data)
                               :direction (:direction data)
                               :writingMode "vertical-rl"
                               :textOrientation "upright"
                               :textAutospace "normal"
                               :whiteSpace "pre"
                               :fill (str "url(#fill-" index "-" render-id ")")}
                          font-features)

              emphasis-font-size-num (if (js/isNaN font-size)
                                       0
                                       (* font-size emphasis-font-scale))

              warichu-font-size-num (if (js/isNaN font-size)
                                      0
                                      (* font-size warichu-font-scale))
              warichu-style (add-font-features!
                             #js {:fontFamily (:font-family data)
                                  :fontSize (when (pos? warichu-font-size-num)
                                              (dm/str warichu-font-size-num "px"))
                                  :fontWeight (:font-weight data)
                                  :fontStyle (:font-style data)
                                  :direction (:direction data)
                                  :writingMode "vertical-rl"
                                  :textOrientation "upright"
                                  :textAutospace "normal"
                                  :whiteSpace "pre"
                                  :fill (str "url(#fill-" index "-" render-id ")")}
                             font-features)
              emphasis-style (add-font-features!
                              #js {:fontFamily (:font-family data)
                                   :fontSize (when (pos? emphasis-font-size-num)
                                               (dm/str emphasis-font-size-num "px"))
                                   :fontWeight (:font-weight data)
                                   :fontStyle (:font-style data)
                                   :direction (:direction data)
                                   :writingMode "vertical-rl"
                                   :textOrientation "upright"
                                   :textAutospace "normal"
                                   :whiteSpace "pre"
                                   :fill (str "url(#fill-" index "-" render-id ")")}
                              font-features)

              props (if vertical?
                      ;; Vertical strip: glyphs run down the column; x is
                      ;; the column's central axis and y the strip top
                      ;; (stored y is the strip bottom).
                      #js {:key (dm/str "text-" (:id shape) "-" index)
                           :x (+ (:x data) (/ (:width data) 2))
                           :y (- (:y data) (:height data))
                           :textLength (:height data)
                           :lengthAdjust "spacingAndGlyphs"
                           :style (-> base-style
                                      (obj/set! "writingMode" "vertical-rl")
                                      (obj/set! "textOrientation" (or (:text-orientation data) "mixed"))
                                      (obj/set! "textAutospace" "normal")
                                      (obj/set! "fill" (str "url(#fill-" index "-" render-id ")")))}
                      (-> #js {:key (dm/str "text-" (:id shape) "-" index)
                               :x (if rtl? (+ (:x data) (:width data)) (:x data))
                               :y (:y data)
                               :dominantBaseline "ideographic"
                               :textLength (:width data)
                               :lengthAdjust "spacingAndGlyphs"
                               :style (obj/set! base-style "fill" (str "url(#fill-" index "-" render-id ")"))}
                          (cond-> browser-props
                            (obj/merge! browser-props))))
              shape (-> shape
                        (assoc :fills (:fills data))
                        ;; The text elements have the shadow and blur already applied in the
                        ;; group parent.
                        (dissoc :shadow :blur))

              ;; Need to create new render-id per text-block
              render-id (dm/str render-id "-" index)]

          [:& (mf/provider muc/render-id) {:key index :value render-id}
           ;; Text fills definition. Need to be defined per-text block
           [:defs
            [:& fills/fills          {:shape shape :render-id render-id}]]

           [:& shape-custom-strokes {:shape shape :position index :render-id render-id}
            (if warichu?
              ;; Warichu: two half-size sub-columns within the strip, the
              ;; first (reading order) on the right.
              (let [text        (:text data)
                    first-chars (warichu-split-chars text)
                    centre      (+ (:x data) (/ (:width data) 2))
                    quarter     (/ warichu-font-size-num 2)
                    y           (- (:y data) (:height data))]
                [:g {:key (dm/str "warichu-" (:id shape) "-" index)}
                 [:> :text {:x (+ centre quarter)
                            :y y
                            :style warichu-style}
                  (subs text 0 first-chars)]
                 [:> :text {:x (- centre quarter)
                            :y y
                            :style warichu-style}
                  (subs text first-chars)]])
              [:> :text props (:text data)])]
           (when ruby?
             [:> :text {:key (dm/str "ruby-" (:id shape) "-" index)
                        :x (+ (:x data) (:width data) (/ ruby-font-size-num 2))
                        :y (- (:y data) (:height data))
                        :textLength (:height data)
                        :lengthAdjust "spacingAndGlyphs"
                        :style ruby-style}
              ruby])
           ;; Emphasis marks (圏点): one half-size mark per base character in
           ;; the right-side gutter, spread over the strip like the base text.
           (when emphasis?
             [:> :text {:key (dm/str "emphasis-" (:id shape) "-" index)
                        :x (+ (:x data) (:width data) (/ emphasis-font-size-num 2))
                        :y (- (:y data) (:height data))
                        :textLength (:height data)
                        :lengthAdjust "spacingAndGlyphs"
                        :style emphasis-style}
              (emphasis-marks-text (:text data) emphasis-mark)])]))]]))
