;; This Source Code Form is subject to the terms of the Mozilla Public
;; License, v. 2.0. If a copy of the MPL was not distributed with this
;; file, You can obtain one at http://mozilla.org/MPL/2.0/.
;;
;; Copyright (c) KALEIDOS INC Sucursal en España SL

(ns frontend-tests.render-wasm.texts-test
  "Unit tests for CJK script classification and the Han-unification
   resolution policy used to pick Noto fallback fonts."
  (:require
   [app.render-wasm.api.texts :as texts]
   [app.render-wasm.wasm :as wasm]
   [cljs.test :as t :include-macros true]))

(def ^:private write-spans @#'texts/write-spans)

(defn- langs [text]
  (texts/collect-used-languages #{} text))

(t/deftest write-spans-serializes-font-features-in-reserved-byte
  (let [sentinel (js-obj)
        previous (if (.hasOwnProperty wasm/serializers "font-features")
                   (unchecked-get wasm/serializers "font-features")
                   sentinel)]
    (try
      (aset wasm/serializers "font-features" #js {"none" 0 "palt" 1 "vpal" 2})
      (let [buffer (js/ArrayBuffer. 256)
            dview  (js/DataView. buffer)
            span   {:text "日本語"
                    :font-size "16"
                    :font-weight "400"
                    :font-features "vpal"}
            paragraph {:font-size "16"
                       :font-weight "400"
                       :line-height "1"}]
        (write-spans 0 dview [span] paragraph)
        (t/is (= 2 (.getUint8 dview 8)))
        (t/is (= 0 (.getUint8 dview 9)))
        (t/is (= 0 (.getUint8 dview 10)))
        (t/is (= 0 (.getUint8 dview 11))))
      (finally
        (if (identical? sentinel previous)
          (js-delete wasm/serializers "font-features")
          (aset wasm/serializers "font-features" previous))))))

(t/deftest write-spans-serializes-counted-digits-tcy
  (let [sentinel (js-obj)
        previous (if (.hasOwnProperty wasm/serializers "text-combine-upright")
                   (unchecked-get wasm/serializers "text-combine-upright")
                   sentinel)]
    (try
      (aset wasm/serializers "text-combine-upright"
            #js {"none" 0 "all" 1 "digits" 2 "digits2" 3 "digits3" 4})
      (let [buffer (js/ArrayBuffer. 256)
            dview  (js/DataView. buffer)
            span   {:text "平成31年"
                    :font-size "16"
                    :font-weight "400"
                    :text-combine-upright "digits2"}
            paragraph {:font-size "16"
                       :font-weight "400"
                       :line-height "1"}]
        (write-spans 0 dview [span] paragraph)
        ;; Byte 5 of the span attr block carries text-combine-upright.
        (t/is (= 3 (.getUint8 dview 5))))
      (finally
        (if (identical? sentinel previous)
          (js-delete wasm/serializers "text-combine-upright")
          (aset wasm/serializers "text-combine-upright" previous))))))

(t/deftest classification-kana
  ;; Hiragana/katakana are unambiguously Japanese.
  (t/is (= #{:japanese} (langs "ひらがなとカタカナ")))
  ;; Half-width katakana too.
  (t/is (= #{:japanese} (langs "ﾃﾞｻﾞｲﾝ"))))

(t/deftest classification-han-is-ambiguous
  ;; Kanji-only text (han-unification fixture) must NOT classify as a
  ;; concrete language; it is ambiguous Han.
  (t/is (= #{:han} (langs "東京都渋谷区神南一丁目"))))

(t/deftest classification-cjk-punctuation
  ;; CJK punctuation and full-width forms match the shared class
  ;; (previously they matched no range at all).
  (t/is (= #{:cjk-punctuation} (langs "、。「」『』（）")))
  (t/is (= #{:cjk-punctuation} (langs "！？：；１２３ＡＢＣ"))))

(t/deftest classification-mixed-japanese
  (t/is (= #{:japanese :han :cjk-punctuation}
           (langs "「こんにちは」と彼は言った。"))))

(t/deftest classification-korean
  (t/is (= #{:korean} (langs "안녕하세요"))))

(t/deftest resolve-kana-wins-over-locale
  ;; Kana in the same content implies Japanese regardless of locale.
  (t/is (= #{:japanese}
           (texts/resolve-ambiguous-cjk #{:japanese :han :cjk-punctuation} "zh")))
  (t/is (= #{:japanese}
           (texts/resolve-ambiguous-cjk #{:japanese :han} "en"))))

(t/deftest resolve-hangul-wins-over-locale
  (t/is (= #{:korean}
           (texts/resolve-ambiguous-cjk #{:korean :han} "ja"))))

(t/deftest resolve-han-only-uses-locale
  (t/is (= #{:japanese} (texts/resolve-ambiguous-cjk #{:han} "ja")))
  (t/is (= #{:japanese} (texts/resolve-ambiguous-cjk #{:han} "ja_paid")))
  (t/is (= #{:korean}   (texts/resolve-ambiguous-cjk #{:han} "ko")))
  (t/is (= #{:chinese}  (texts/resolve-ambiguous-cjk #{:han} "zh_cn"))))

(t/deftest resolve-han-only-defaults-to-chinese
  ;; Without kana/hangul and without a CJK locale, keep the previous
  ;; behavior (Noto Sans SC).
  (t/is (= #{:chinese} (texts/resolve-ambiguous-cjk #{:han} "en")))
  (t/is (= #{:chinese} (texts/resolve-ambiguous-cjk #{:han} nil))))

(t/deftest resolve-punctuation-only
  (t/is (= #{:japanese} (texts/resolve-ambiguous-cjk #{:cjk-punctuation} "ja")))
  (t/is (= #{:chinese}  (texts/resolve-ambiguous-cjk #{:cjk-punctuation} "en"))))

(t/deftest resolve-leaves-unambiguous-sets-alone
  (t/is (= #{:latin-ext} (texts/resolve-ambiguous-cjk #{:latin-ext} "ja")))
  (t/is (= #{} (texts/resolve-ambiguous-cjk #{} "ja")))
  ;; Other detected languages survive resolution.
  (t/is (= #{:japanese :cyrillic}
           (texts/resolve-ambiguous-cjk #{:han :cyrillic} "ja"))))

(t/deftest resolve-han-unification-fixture
  ;; Acceptance case from render-wasm/fixtures/japanese-typography.json:
  ;; a kanji-only Japanese address resolves to Japanese under a ja locale.
  (t/is (= #{:japanese}
           (texts/resolve-ambiguous-cjk (langs "東京都渋谷区神南一丁目") "ja"))))
