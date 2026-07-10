;; This Source Code Form is subject to the terms of the Mozilla Public
;; License, v. 2.0. If a copy of the MPL was not distributed with this
;; file, You can obtain one at http://mozilla.org/MPL/2.0/.
;;
;; Copyright (c) KALEIDOS INC Sucursal en España SL

(ns app.main.ui.workspace.sidebar.options.menus.text
  (:require-macros [app.main.style :as stl])
  (:require
   [app.common.data :as d]
   [app.common.types.text :as txt]
   [app.common.uuid :as uuid]
   [app.config :as cf]
   [app.main.data.workspace.libraries :as dwl]
   [app.main.data.workspace.shapes :as dwsh]
   [app.main.data.workspace.shortcuts :as sc]
   [app.main.data.workspace.texts :as dwt]
   [app.main.data.workspace.texts-v3 :as dwt-v3]
   [app.main.data.workspace.tokens.application :as dwta]
   [app.main.data.workspace.undo :as dwu]
   [app.main.data.workspace.wasm-text :as dwwt]
   [app.main.features :as features]
   [app.main.refs :as refs]
   [app.main.store :as st]
   [app.main.ui.components.title-bar :refer [title-bar*]]
   [app.main.ui.context :as ctx]
   [app.main.ui.ds.buttons.icon-button :refer [icon-button*]]
   [app.main.ui.ds.controls.input :refer [input*]]
   [app.main.ui.ds.controls.radio-buttons :refer [radio-buttons*]]
   [app.main.ui.ds.controls.select :refer [select*]]
   [app.main.ui.ds.controls.shared.searchable-options-dropdown :refer [searchable-options-dropdown*]]
   [app.main.ui.ds.foundations.assets.icon :as i]
   [app.main.ui.hooks :as hooks]
   [app.main.ui.workspace.sidebar.options.menus.token-typography-row :refer [token-typography-row*]]
   [app.main.ui.workspace.sidebar.options.menus.typography :refer [text-options* typography-entry*]]
   [app.main.ui.workspace.tokens.management.forms.controls.utils :as csu]
   [app.util.dom :as dom]
   [app.util.i18n :as i18n :refer [tr]]
   [app.util.object :as obj]
   [app.util.text.content :as content]
   [app.util.text.ui :as txu]
   [app.util.timers :as ts]
   [beicon.v2.core :as rx]
   [potok.v2.core :as ptk]
   [rumext.v2 :as mf]))

;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;
;; Constants
;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;

(def ^:private token-typography-row-enabled?
  "True when the token-typography-row feature flag is enabled.
  Evaluated once at module load time; cf/flags is immutable after startup."
  (contains? cf/flags :token-typography-row))

(defn- radio-selected
  ([value]
   (radio-selected value ""))
  ([value default]
   (cond
     (= value :multiple) ""
     (or (nil? value)
         (and (string? value) (empty? value))) default
     (keyword? value) (d/name value)
     (string? value) value
     :else (str value))))

;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;
;; Sub-components
;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;

(mf/defc text-align-options*
  [{:keys [values on-change on-blur]}]
  (let [options
        (mf/with-memo []
          [{:value "left"
            :id    "text-align-left"
            :label (tr "workspace.options.text-options.text-align-left")
            :icon  i/text-align-left}
           {:value "center"
            :id    "text-align-center"
            :label (tr "workspace.options.text-options.text-align-center")
            :icon  i/text-align-center}
           {:value "right"
            :id    "text-align-right"
            :label (tr "workspace.options.text-options.text-align-right")
            :icon  i/text-align-right}
           {:value "justify"
            :id    "text-align-justify"
            :label (tr "workspace.options.text-options.text-align-justify")
            :icon  i/text-justify}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur)
         (fn [value]
           (on-change {:text-align value})
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :align-options)}
     [:> radio-buttons* {:selected  (radio-selected (:text-align values))
                         :on-change handle-change
                         :name      "align-text-options"
                         :options   options}]]))

(mf/defc text-direction-options*
  [{:keys [values on-change on-blur]}]
  (let [direction (radio-selected (:text-direction values))
        options
        (mf/with-memo []
          [{:value "ltr"
            :id    "ltr-text-direction"
            :label (tr "workspace.options.text-options.direction-ltr")
            :icon  i/text-ltr}
           {:value "rtl"
            :id    "rtl-text-direction"
            :label (tr "workspace.options.text-options.direction-rtl")
            :icon  i/text-rtl}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur direction)
         (fn [value]
           (on-change {:text-direction (if (= value direction) "none" value)})
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :text-direction-options)}
     [:> radio-buttons* {:selected  direction
                         :on-change handle-change
                         :name      "text-direction-options"
                         :options   options}]]))

(mf/defc writing-mode-options*
  [{:keys [values on-change on-blur]}]
  (let [writing-mode (radio-selected (:writing-mode values) "horizontal-tb")
        options
        (mf/with-memo []
          [{:value "horizontal-tb"
            :id    "horizontal-tb-writing-mode"
            :label (tr "workspace.options.text-options.writing-mode-horizontal")
            :icon  i/writing-mode-horizontal}
           {:value "vertical-rl"
            :id    "vertical-rl-writing-mode"
            :label (tr "workspace.options.text-options.writing-mode-vertical")
            :icon  i/writing-mode-vertical}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur)
         (fn [value]
           (on-change {:writing-mode value})
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :writing-mode-options)}
     [:> radio-buttons* {:selected  writing-mode
                         :on-change handle-change
                         :name      "writing-mode-options"
                         :options   options}]]))

(mf/defc text-orientation-options*
  [{:keys [values on-change on-blur]}]
  ;; The v2 editor can read the paragraph orientation back as an empty
  ;; string when it is unset; treat that (and nil) as the "mixed" default.
  (let [text-orientation (radio-selected (:text-orientation values) "mixed")
        options
        (mf/with-memo []
          [{:value "mixed"
            :id    "mixed-text-orientation"
            :label (tr "workspace.options.text-options.text-orientation-mixed")
            :icon  i/text-orientation-mixed}
           {:value "upright"
            :id    "upright-text-orientation"
            :label (tr "workspace.options.text-options.text-orientation-upright")
            :icon  i/text-orientation-upright}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur)
         (fn [value]
           (on-change {:text-orientation value})
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :text-orientation-options)}
     [:> radio-buttons* {:selected  text-orientation
                         :on-change handle-change
                         :name      "text-orientation-options"
                         :options   options}]]))

(mf/defc text-combine-upright-options*
  ;; Tate-chu-yoko: a span-scoped toggle that lays a short horizontal run
  ;; (typically 2-4 digits) upright inside a vertical column. Applies to the
  ;; current text selection through the shared node-attr on-change; absence
  ;; ("none") is the default vertical behavior. The digits mode carries a
  ;; max run length ("digits" = 4, "digits2"/"digits3" = 2/3) picked with a
  ;; count select shown while digits is active.
  [{:keys [values on-change on-blur]}]
  (let [text-combine-upright (radio-selected (:text-combine-upright values) "none")
        digits?  (case text-combine-upright
                   ("digits" "digits2" "digits3") true
                   false)
        selected (if digits? "digits" text-combine-upright)
        options
        (mf/with-memo []
          [{:value "none"
            :id    "none-text-combine-upright"
            :label (tr "workspace.options.text-options.text-combine-upright-none")
            :icon  i/text-orientation-mixed}
           {:value "all"
            :id    "all-text-combine-upright"
            :label (tr "workspace.options.text-options.text-combine-upright-all")
            :icon  i/text-orientation-upright}
           {:value "digits"
            :id    "digits-text-combine-upright"
            :label (tr "workspace.options.text-options.text-combine-upright-digits")
            :icon  i/text-orientation-upright}])

        ;; select* matches and reports options by :id, so the id is the
        ;; persisted attr value.
        count-options
        (mf/with-memo []
          [{:id    "digits2"
            :label (tr "workspace.options.text-options.text-combine-upright-digits-2")}
           {:id    "digits3"
            :label (tr "workspace.options.text-options.text-combine-upright-digits-3")}
           {:id    "digits"
            :label (tr "workspace.options.text-options.text-combine-upright-digits-4")}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur)
         (fn [value]
           (on-change {:text-combine-upright value})
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :text-combine-upright-options)}
     [:> radio-buttons* {:selected  selected
                         :on-change handle-change
                         :name      "text-combine-upright-options"
                         :options   options}]
     (when digits?
       [:> select* {:default-selected text-combine-upright
                    :aria-label (tr "workspace.options.text-options.text-combine-upright-digits-count")
                    :options count-options
                    :on-change handle-change}])]))

(mf/defc ruby-options*
  [{:keys [values on-change on-blur]}]
  (let [ruby       (radio-selected (:ruby values))
        ruby*      (mf/use-state ruby)
        value      (deref ruby*)

        commit!
        (mf/use-fn
         (mf/deps value on-change on-blur)
         (fn []
           (on-change {:ruby value})
           (when (some? on-blur) (on-blur))))

        handle-change
        (mf/use-fn
         (fn [event]
           (reset! ruby* (dom/get-target-val event))))

        handle-key-down
        (mf/use-fn
         (mf/deps commit!)
         (fn [event]
           (when (= "Enter" (.-key event))
             (dom/blur! (dom/get-target event)))))]

    (mf/with-effect [ruby]
      (reset! ruby* ruby))

    [:> input* {:class       (stl/css :ruby-input)
                :label       (tr "workspace.options.text-options.ruby")
                :placeholder (tr "workspace.options.text-options.ruby-placeholder")
                :value       value
                :on-change   handle-change
                :on-blur     commit!
                :on-key-down handle-key-down}]))

(mf/defc warichu-options*
  ;; Warichu (割注): a span-scoped toggle that renders the selection as two
  ;; half-size lines stacked inline within one column position of the
  ;; vertical flow. Applies to the current selection through the shared
  ;; node-attr on-change; "none" is the default.
  [{:keys [values on-change on-blur]}]
  (let [warichu (radio-selected (:warichu values) "none")
        options
        (mf/with-memo []
          [{:value "none"
            :id    "none-warichu"
            :label (tr "workspace.options.text-options.warichu-none")
            :icon  i/text-orientation-mixed}
           {:value "warichu"
            :id    "warichu-warichu"
            :label (tr "workspace.options.text-options.warichu")
            :icon  i/text-orientation-upright}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur)
         (fn [value]
           (on-change {:warichu value})
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :warichu-options)}
     [:> radio-buttons* {:selected  warichu
                         :on-change handle-change
                         :name      "warichu-options"
                         :options   options}]]))

(mf/defc font-features-options*
  ;; Japanese proportional metric alternates. `palt` is typically used for
  ;; horizontal composition and `vpal` for vertical composition; the value is
  ;; span-scoped and passed through browser, export, and render-wasm paths.
  [{:keys [values on-change on-blur]}]
  (let [font-features (radio-selected (:font-features values) "none")
        options
        (mf/with-memo []
          ;; select* matches and reports options by :id, so the id is the
          ;; persisted attr value.
          [{:id "none"
            :label (tr "workspace.options.text-options.font-features-none")}
           {:id "palt"
            :label (tr "workspace.options.text-options.font-features-palt")}
           {:id "vpal"
            :label (tr "workspace.options.text-options.font-features-vpal")}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur)
         (fn [value]
           (on-change {:font-features value})
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :font-features-options)}
     [:> select* {:default-selected font-features
                  :aria-label (tr "workspace.options.text-options.font-features")
                  :options options
                  :on-change handle-change}]]))

(mf/defc text-emphasis-options*
  ;; Emphasis marks (圏点 / bouten): a span-scoped style drawn beside each base
  ;; character in vertical writing. Applies to the current selection through the
  ;; shared node-attr on-change; "none" is the default.
  [{:keys [values on-change on-blur]}]
  (let [text-emphasis (radio-selected (:text-emphasis values) "none")
        options
        (mf/with-memo []
          [{:value "none" :id "none-text-emphasis"
            :label (tr "workspace.options.text-options.text-emphasis-none")}
           {:value "filled-dot" :id "filled-dot-text-emphasis"
            :label (tr "workspace.options.text-options.text-emphasis-filled-dot")}
           {:value "open-dot" :id "open-dot-text-emphasis"
            :label (tr "workspace.options.text-options.text-emphasis-open-dot")}
           {:value "filled-circle" :id "filled-circle-text-emphasis"
            :label (tr "workspace.options.text-options.text-emphasis-filled-circle")}
           {:value "open-circle" :id "open-circle-text-emphasis"
            :label (tr "workspace.options.text-options.text-emphasis-open-circle")}
           {:value "filled-sesame" :id "filled-sesame-text-emphasis"
            :label (tr "workspace.options.text-options.text-emphasis-filled-sesame")}
           {:value "open-sesame" :id "open-sesame-text-emphasis"
            :label (tr "workspace.options.text-options.text-emphasis-open-sesame")}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur)
         (fn [value]
           (on-change {:text-emphasis value})
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :text-emphasis-options)}
     [:> select* {:default-selected text-emphasis
                  :aria-label (tr "workspace.options.text-options.text-emphasis")
                  :options options
                  :on-change handle-change}]]))

(mf/defc vertical-align*
  [{:keys [values on-change on-blur]}]
  (let [vertical-align (radio-selected (:vertical-align values) "top")
        options
        (mf/with-memo []
          [{:value "top"
            :id    "vertical-text-align-top"
            :label (tr "workspace.options.text-options.align-top")
            :icon  i/text-top}
           {:value "center"
            :id    "vertical-text-align-center"
            :label (tr "workspace.options.text-options.align-middle")
            :icon  i/text-middle}
           {:value "bottom"
            :id    "vertical-text-align-bottom"
            :label (tr "workspace.options.text-options.align-bottom")
            :icon  i/text-bottom}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur)
         (fn [value]
           (on-change {:vertical-align value})
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :vertical-align-options)}
     [:> radio-buttons* {:selected  vertical-align
                         :on-change handle-change
                         :name      "vertical-align-text-options"
                         :options   options}]]))

(mf/defc grow-options*
  [{:keys [ids values on-blur]}]
  (let [grow-type       (:grow-type values)
        selected        (radio-selected grow-type)
        editor-instance (mf/deref refs/workspace-editor)
        options
        (mf/with-memo []
          [{:value "fixed"
            :id    "text-fixed-grow"
            :label (tr "workspace.options.text-options.grow-fixed")
            :icon  i/text-fixed}
           {:value "auto-width"
            :id    "text-auto-width-grow"
            :label (tr "workspace.options.text-options.grow-auto-width")
            :icon  i/text-auto-width}
           {:value "auto-height"
            :id    "text-auto-height-grow"
            :label (tr "workspace.options.text-options.grow-auto-height")
            :icon  i/text-auto-height}])

        handle-change
        (mf/use-fn
         (mf/deps ids on-blur editor-instance)
         (fn [value]
           (on-blur)
           (let [uid (js/Symbol)
                 grow-type (keyword value)]
             (st/emit! (dwu/start-undo-transaction uid))
             (when (features/active-feature? @st/state "text-editor/v2")
               (let [content (when editor-instance
                               (content/dom->cljs (dwt/get-editor-root editor-instance)))]
                 (when (some? content)
                   (st/emit! (dwt/v2-update-text-shape-content (first ids) content :finalize? true)))))

             (st/emit! (dwsh/update-shapes ids #(assoc % :grow-type grow-type)))

             (when (features/active-feature? @st/state "render-wasm/v1")
               (st/emit! (dwwt/resize-wasm-text-all ids)
                         (ptk/data-event :layout/update {:ids ids})))
             ;; We asynchronously commit so every sychronous event is resolved first and inside the transaction
             (ts/schedule #(st/emit! (dwu/commit-undo-transaction uid))))
           (when (some? on-blur) (on-blur))))]

    [:div {:class (stl/css :grow-options)}
     [:> radio-buttons* {:selected  selected
                         :on-change handle-change
                         :name      "grow-text-options"
                         :options   options}]]))

(mf/defc text-decoration-options*
  [{:keys [values on-change on-blur token-applied]}]
  (let [text-decoration (radio-selected (:text-decoration values))
        options
        (mf/with-memo [token-applied]
          [{:value    "underline"
            :id       "underline-text-decoration"
            :disabled (and token-typography-row-enabled? (some? token-applied))
            :label    (tr "workspace.options.text-options.underline" (sc/get-tooltip :underline))
            :icon     i/text-underlined}
           {:value    "line-through"
            :id       "line-through-text-decoration"
            :disabled (and token-typography-row-enabled? (some? token-applied))
            :label    (tr "workspace.options.text-options.strikethrough" (sc/get-tooltip :line-through))
            :icon     i/text-stroked}])

        handle-change
        (mf/use-fn
         (mf/deps on-change on-blur)
         (fn [value]
           (on-change {:text-decoration value})
           (when (some? on-blur)
             (on-blur))))]

    [:div {:class (stl/css :text-decoration-options)}
     [:> radio-buttons* {:selected     (if (= text-decoration "none")
                                         ""
                                         (radio-selected text-decoration))
                         :on-change    handle-change
                         :name         "text-decoration-options"
                         :disabled     (and token-typography-row-enabled? (some? token-applied))
                         :allow-empty  true
                         :options      options}]]))

;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;
;; Helpers
;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;

(defn- get-option-by-name [options name]
  (let [options (if (delay? options) (deref options) options)]
    (d/seek #(= name (get % :name)) options)))

(defn- resolve-delay [tokens]
  (if (delay? tokens) @tokens tokens))

(defn- find-token-by-id [tokens id]
  (->> (:typography tokens)
       (d/seek #(= (:id %) (uuid/uuid id)))))

(defn- check-props [n-props o-props]
  (let [o-values (unchecked-get o-props "values")
        n-values (unchecked-get n-props "values")]
    (and (identical? (unchecked-get n-props "ids")
                     (unchecked-get o-props "ids"))
         (identical? (unchecked-get n-props "type")
                     (unchecked-get o-props "type"))
         (identical? (unchecked-get n-props "appliedTokens")
                     (unchecked-get o-props "appliedTokens"))
         (identical? (unchecked-get n-props "fileId")
                     (unchecked-get o-props "fileId"))
         (identical? (unchecked-get n-props "typographies")
                     (unchecked-get o-props "typographies"))
         (identical? (get o-values :fills)
                     (get n-values :fills))
         (identical? (get o-values :font-family)
                     (get n-values :font-family))
         (identical? (get o-values :font-id)
                     (get n-values :font-id))
         (identical? (get o-values :font-size)
                     (get n-values :font-size))
         (identical? (get o-values :font-style)
                     (get n-values :font-style))
         (identical? (get o-values :font-variant-id)
                     (get n-values :font-variant-id))
         (identical? (get o-values :font-weight)
                     (get n-values :font-weight))
         (identical? (get o-values :grow-type)
                     (get n-values :grow-type))
         (identical? (get o-values :letter-spacing)
                     (get n-values :letter-spacing))
         (identical? (get o-values :line-height)
                     (get n-values :line-height))
         (identical? (get o-values :text-align)
                     (get n-values :text-align))
         (identical? (get o-values :text-decoration)
                     (get n-values :text-decoration))
         (identical? (get o-values :text-direction)
                     (get n-values :text-direction))
         (identical? (get o-values :writing-mode)
                     (get n-values :writing-mode))
         (identical? (get o-values :text-orientation)
                     (get n-values :text-orientation))
         (identical? (get o-values :text-combine-upright)
                     (get n-values :text-combine-upright))
         (identical? (get o-values :warichu)
                     (get n-values :warichu))
         (identical? (get o-values :font-features)
                     (get n-values :font-features))
         (identical? (get o-values :text-emphasis)
                     (get n-values :text-emphasis))
         (identical? (get o-values :ruby)
                     (get n-values :ruby))
         (identical? (get o-values :text-transform)
                     (get n-values :text-transform))
         (identical? (get o-values :typography-ref-file)
                     (get n-values :typography-ref-file))
         (identical? (get o-values :typography-ref-id)
                     (get n-values :typography-ref-id))
         (identical? (get o-values :vertical-align)
                     (get n-values :vertical-align)))))

;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;
;; Main component
;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;;

(mf/defc text-menu*
  {::mf/wrap [#(mf/memo' % check-props)]}
  [{:keys [ids type values applied-tokens libraries file-id typographies]}]

  (let [;; --- UI state
        menu-state*          (mf/use-state {:main-menu true
                                            :more-options false})
        menu-state           (deref menu-state*)
        main-menu-open?      (:main-menu menu-state)
        more-options-open?   (:more-options menu-state)

        token-dropdown-open* (mf/use-state false)
        token-dropdown-open? (deref token-dropdown-open*)

        ;; --- Applied token
        applied-token-name   (:typography applied-tokens)
        current-token-name*  (mf/use-state applied-token-name)
        current-token-name   (deref current-token-name*)

        ;; --- Available tokens
        active-tokens        (mf/use-ctx ctx/active-tokens-by-type)
        typography-tokens    (mf/with-memo [active-tokens] (csu/filter-tokens-for-input active-tokens :typography))

        ;; --- Dropdown
        listbox-id           (mf/use-id)
        nodes-ref            (mf/use-ref nil)
        dropdown-ref         (mf/use-ref nil)

        dropdown-options
        (mf/with-memo [typography-tokens]
          (csu/get-token-dropdown-options typography-tokens nil))

        selected-token-id*
        (mf/use-state #(when (and (not= :multiple current-token-name) current-token-name)
                         (:id (get-option-by-name dropdown-options current-token-name))))
        selected-token-id (deref selected-token-id*)

        ;; --- Typography
        typography-id      (:typography-ref-id values)
        typography-file-id (:typography-ref-file values)

        typography
        (mf/with-memo [typography-id typography-file-id file-id libraries]
          (cond
            (and typography-id
                 (not= typography-id :multiple)
                 (not= typography-file-id file-id))
            (-> (get-in libraries [typography-file-id :data :typographies typography-id])
                (assoc :file-id typography-file-id))

            (and typography-id
                 (not= typography-id :multiple)
                 (= typography-file-id file-id))
            (get typographies typography-id)))

        ;; --- Helpers
        multiple?       (->> values vals (d/seek #(= % :multiple)))

        vertical-text-enabled?
        (features/use-feature "text-vertical/v1")

        apply-token!
        (mf/use-fn
         (mf/deps ids typography-tokens)
         (fn [id]
           (let [token (find-token-by-id (resolve-delay typography-tokens) id)]
             (reset! selected-token-id* id)
             (reset! token-dropdown-open* false)
             (st/emit!
              (dwta/apply-token {:shape-ids         ids
                                 :attributes        #{:typography}
                                 :token             token
                                 :on-update-shape   dwta/update-typography})))))
        label
        (mf/with-memo [type]
          (case type
            :multiple (tr "workspace.options.text-options.title-selection")
            :group (tr "workspace.options.text-options.title-group")
            (tr "workspace.options.text-options.title")))
        set-option-ref
        (mf/use-fn
         (fn [node]
           (let [state (d/nilv (mf/ref-val nodes-ref) #js {})
                 id    (dom/get-data node "id")]
             (mf/set-ref-val! nodes-ref (obj/set! state id node))
             (fn []
               (let [state (d/nilv (mf/ref-val nodes-ref) #js {})]
                 (mf/set-ref-val! nodes-ref (obj/unset! state id)))))))

        ;; --- Toggles
        toggle-main-menu
        (mf/use-fn
         #(swap! menu-state* update :main-menu not))

        toggle-more-options
        (mf/use-fn
         #(swap! menu-state* update :more-options not))

        toggle-token-dropdown
        (mf/use-fn
         #(swap! token-dropdown-open* not))

        ;; --- Event handlers
        on-option-click
        (mf/use-fn
         (mf/deps apply-token!)
         (fn [event]
           (dom/stop-propagation event)
           (let [id (dom/get-data (dom/get-current-target event) "id")]
             (apply-token! id))))

        emit-update!
        (mf/use-fn
         (mf/deps values)
         (fn [ids attrs]
           (let [updated-attrs (-> (merge (txt/get-default-text-attrs) values attrs)
                                   (select-keys txt/text-node-attrs))]
             (when (features/active-feature? @st/state "text-editor-wasm/v1")
               (st/emit! (dwt-v3/v3-update-text-editor-styles (first ids) attrs)))
             (st/emit! (dwt/save-font updated-attrs)
                       (dwt/update-all-attrs ids attrs)))))

        on-change
        (mf/use-fn
         (mf/deps ids emit-update!)
         (fn [attrs]
           (emit-update! ids attrs)))

        on-convert-to-typography
        (mf/use-fn
         (mf/deps values ids file-id emit-update!)
         (fn [_]
           (let [set-values (-> (d/without-nils values)
                                (select-keys (d/concat-vec txt/text-font-attrs
                                                           txt/text-spacing-attrs
                                                           txt/text-transform-attrs)))
                 typography (-> (merge txt/default-typography set-values)
                                (dwt/generate-typography-name))
                 id         (uuid/next)]
             (st/emit! (dwl/add-typography (assoc typography :id id) false))
             (emit-update! ids {:typography-ref-id id :typography-ref-file file-id}))))

        handle-detach-typography
        (mf/use-fn
         (mf/deps on-change)
         #(on-change {:typography-ref-file nil :typography-ref-id nil}))

        handle-change-typography
        (mf/use-fn
         (mf/deps typography file-id)
         (fn [changes]
           (st/emit! (dwl/update-typography (merge typography changes) file-id))))

        detach-token
        (mf/use-fn
         (mf/deps ids)
         (fn [token-name]
           (st/emit! (dwta/unapply-token {:token-name  token-name
                                          :attributes  #{:typography}
                                          :shape-ids   ids}))))

        handle-detach-all-tokens
        (mf/use-fn
         (mf/deps ids)
         (fn []
           (st/emit! (dwta/unapply-multiple-tokens {:attributes  #{:typography}
                                                    :shape-ids   ids}))))

        expand-stream
        (mf/with-memo []
          (->> st/stream (rx/filter (ptk/type? :expand-text-more-options))))

        on-text-blur
        (mf/use-fn
         (fn []
           (ts/schedule
            100
            (fn []
              (when (not= "INPUT" (-> (dom/get-active) dom/get-tag-name))
                (dom/focus! (txu/get-text-editor-content)))))))

        common-props (mf/props
                      {:ids         ids
                       :values      values
                       :on-change   on-change
                       :show-recent true
                       :on-blur     on-text-blur})]

    (hooks/use-stream
     expand-stream
     #(swap! menu-state* assoc :more-options true))

    (mf/with-effect [applied-token-name]
      (reset! current-token-name* applied-token-name))

    (mf/with-effect [applied-token-name dropdown-options]
      (reset! selected-token-id*
              (when (and (not= :multiple applied-token-name) applied-token-name)
                (:id (get-option-by-name dropdown-options applied-token-name)))))

    (mf/with-effect [token-dropdown-open?]
      (when token-dropdown-open?
        (ts/schedule 0 #(some-> (mf/ref-val dropdown-ref) dom/focus!))))

    [:section {:class      (stl/css :element-set)
               :aria-label (tr "workspace.options.text-options.text-section")}
     [:div {:class (stl/css :element-title)}
      [:> title-bar* {:collapsable  true
                      :collapsed    (not main-menu-open?)
                      :on-collapsed toggle-main-menu
                      :title        label
                      :class        (stl/css :title-spacing-text)}
       [:*
        (when (and token-typography-row-enabled? (some? (resolve-delay typography-tokens)) (not typography))
          [:> icon-button* {:variant           "ghost"
                            :aria-label        (tr "ds.inputs.numeric-input.open-token-list-dropdown")
                            :on-click          toggle-token-dropdown
                            :tooltip-placement "top-left"
                            :icon              i/tokens}])
        (when (and (not typography) (not multiple?) (not applied-token-name))
          [:> icon-button* {:variant           "ghost"
                            :aria-label        (tr "workspace.options.convert-to-typography")
                            :on-click          on-convert-to-typography
                            :tooltip-placement "top-left"
                            :icon              i/add}])]]
      (when (and token-typography-row-enabled? token-dropdown-open?)
        [:> searchable-options-dropdown* {:on-click     on-option-click
                                          :id           listbox-id
                                          :options      (resolve-delay dropdown-options)
                                          :selected     selected-token-id
                                          :align        "right"
                                          :placeholder  (tr "workspace.tokens.search-by-token")
                                          :ref          set-option-ref}])]

     (when main-menu-open?
       [:div {:class (stl/css :element-content)}
        (cond
          (and token-typography-row-enabled? (= :multiple current-token-name) (= typography-id :multiple))
          [:div {:class (stl/css :multiple-typography)}
           [:span {:class (stl/css :multiple-text)}
            (tr "workspace.libraries.text.mixed-tokens-and-assets")]]

          (and token-typography-row-enabled? (= :multiple current-token-name))
          [:div {:class (stl/css :multiple-typography)}
           [:span {:class (stl/css :multiple-text)}
            (tr "workspace.libraries.text.mixed-tokens")]
           [:> icon-button* {:variant    "ghost"
                             :aria-label (tr "workspace.libraries.text.multiple-token-tooltip")
                             :tooltip-placement "top-left"
                             :on-click   handle-detach-all-tokens
                             :icon       i/detach}]]

          (and token-typography-row-enabled? current-token-name)
          [:> token-typography-row* {:token-name    current-token-name
                                     :detach-token  detach-token
                                     :active-tokens (resolve-delay typography-tokens)}]

          (= typography-id :multiple)
          [:div {:class (stl/css :multiple-typography)}
           [:span {:class (stl/css :multiple-text)}
            (tr "workspace.libraries.text.mixed-typography")]
           [:> icon-button* {:variant    "ghost"
                             :aria-label (tr "workspace.libraries.text.multiple-assets-tooltip")
                             :on-click   handle-detach-typography
                             :tooltip-placement "top-left"
                             :icon       i/detach}]]

          typography
          [:> typography-entry* {:file-id    typography-file-id
                                 :typography typography
                                 :is-local   (= typography-file-id file-id)
                                 :on-detach  handle-detach-typography
                                 :on-change  handle-change-typography}]



          :else
          [:> text-options* common-props])

        [:div {:class (stl/css :text-align-options)}
         [:> text-align-options* common-props]
         [:> grow-options* common-props]
         [:> icon-button* {:variant     "ghost"
                           :aria-label  (tr "labels.options")
                           :data-testid "text-align-options-button"
                           :on-click    toggle-more-options
                           :icon        i/menu}]]

        (when more-options-open?
          [:*
           [:div {:class (stl/css :text-decoration-options)}
            [:> vertical-align* common-props]
            [:> text-decoration-options* (mf/spread-props common-props {:token-applied current-token-name})]
            [:> text-direction-options* common-props]]
           (when ^boolean vertical-text-enabled?
             [:*
              [:> writing-mode-options* common-props]
              [:> text-orientation-options* common-props]
              [:> text-combine-upright-options* common-props]
              [:> warichu-options* common-props]
              [:> font-features-options* common-props]
              [:> text-emphasis-options* common-props]
              [:> ruby-options* common-props]])])])]))
