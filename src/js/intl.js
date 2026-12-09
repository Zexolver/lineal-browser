// `Intl` for engines that come without it (both of Lineal's do).
//
// A compact implementation, not the full CLDR: output is English, whatever locale is asked for
// (the locale is remembered and reported back, so code that only passes it around is happy).
// It covers what web apps lean on: dates and times with the usual options, numbers (grouping,
// fraction digits, percent, currency, compact), plural rules, relative times, lists, collation
// and segmentation.
(function (global) {
  "use strict";
  if (typeof global.Intl === "object" && global.Intl && global.Intl.DateTimeFormat) return;
  const host = global.__intlHost;
  delete global.__intlHost;
  const zone = (host && host.timeZone) || "UTC";

  const canonical = (tag) => {
    const parts = String(tag).replace(/_/g, "-").split("-");
    if (!/^[A-Za-z]{2,8}$/.test(parts[0])) throw new RangeError("Incorrect locale information provided");
    return parts.map((p, i) => (i === 0 ? p.toLowerCase() : p.length === 2 ? p.toUpperCase() : p.length === 4 ? p[0].toUpperCase() + p.slice(1).toLowerCase() : p)).join("-");
  };
  const pick = (locales) => {
    const first = Array.isArray(locales) ? locales[0] : locales;
    if (first === undefined || first === null) return "en-US";
    try { return canonical(typeof first === "string" ? first : first.toString()); } catch (e) { return "en-US"; }
  };
  const getCanonicalLocales = (locales) => (locales === undefined ? [] : (Array.isArray(locales) ? locales : [locales]).map(canonical));
  const supported = (locales) => getCanonicalLocales(locales);
  // What is published as `Intl.X`: callable with or without `new`, as the real ones are
  // (`Intl.DateTimeFormat().resolvedOptions()` is a common idiom).
  const published = {};
  const base = (Cls) => {
    const name = Cls.name;
    const F = { [name]: function (locales, options) { return new Cls(locales, options); } }[name];
    F.prototype = Cls.prototype;
    Object.defineProperty(Cls.prototype, "constructor", { value: F, writable: true, configurable: true });
    F.supportedLocalesOf = supported;
    Object.defineProperty(Cls.prototype, Symbol.toStringTag, { value: "Intl." + name, configurable: true });
    published[name] = F;
    return F;
  };

  // ---- numbers ------------------------------------------------------------------------------
  const CURRENCY = { USD: "$", EUR: "€", GBP: "£", JPY: "¥", CNY: "CN¥", INR: "₹", KRW: "₩", BRL: "R$", CAD: "CA$", AUD: "A$", MXN: "MX$", CHF: "CHF", RUB: "RUB", SEK: "SEK", PLN: "PLN" };
  const UNITS = { byte: "byte", kilobyte: "kB", megabyte: "MB", gigabyte: "GB", terabyte: "TB", second: "sec", minute: "min", hour: "hr", day: "day", week: "wk", month: "mth", year: "yr", percent: "%", millisecond: "ms", meter: "m", kilometer: "km", degree: "deg", pixel: "px" };
  const group = (digits) => digits.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  class NumberFormat {
    constructor(locales, options) {
      const o = options || {};
      this._locale = pick(locales);
      this._style = o.style || "decimal";
      this._currency = o.currency ? String(o.currency).toUpperCase() : undefined;
      this._display = o.currencyDisplay || "symbol";
      this._unit = o.unit; this._unitDisplay = o.unitDisplay || "short";
      this._notation = o.notation || "standard"; this._compact = o.compactDisplay || "short";
      this._sign = o.signDisplay || "auto";
      this._grouping = o.useGrouping === undefined ? true : o.useGrouping !== false && o.useGrouping !== "false";
      const dflt = this._style === "currency" ? (this._currency === "JPY" || this._currency === "KRW" ? 0 : 2) : 0;
      this._minInt = o.minimumIntegerDigits || 1;
      this._minFrac = o.minimumFractionDigits === undefined ? dflt : o.minimumFractionDigits;
      const maxDflt = this._style === "currency" ? Math.max(dflt, this._minFrac) : this._style === "percent" ? Math.max(0, this._minFrac) : Math.max(3, this._minFrac);
      this._maxFrac = o.maximumFractionDigits === undefined ? maxDflt : Math.max(o.maximumFractionDigits, this._minFrac);
      this._sig = o.maximumSignificantDigits; this._minSig = o.minimumSignificantDigits;
      if (this._notation === "compact" && o.maximumFractionDigits === undefined && this._sig === undefined) { this._maxFrac = 0; this._compactAuto = true; }
    }
    _digits(n) {
      let text;
      if (this._sig !== undefined || this._minSig !== undefined) {
        text = Number(n.toPrecision(Math.min(21, this._sig || 21))).toString();
        if (/e/.test(text)) text = n.toFixed(0);
      } else {
        text = n.toFixed(Math.min(20, this._maxFrac));
        if (text.includes(".")) {
          let [whole, frac] = text.split(".");
          while (frac.length > this._minFrac && frac.endsWith("0")) frac = frac.slice(0, -1);
          text = frac ? whole + "." + frac : whole;
        }
      }
      let [whole, frac] = text.split(".");
      whole = whole.padStart(this._minInt, "0");
      if (this._grouping) whole = group(whole);
      return frac ? whole + "." + frac : whole;
    }
    formatToParts(value) {
      let n = typeof value === "bigint" ? Number(value) : Number(value);
      const parts = [];
      if (Number.isNaN(n)) return [{ type: "nan", value: "NaN" }];
      const negative = n < 0 || Object.is(n, -0);
      n = Math.abs(n);
      const showSign = this._sign === "always" || (this._sign === "exceptZero" && n !== 0) ? (negative ? "-" : "+") : this._sign === "never" ? "" : negative && n !== 0 ? "-" : "";
      if (showSign) parts.push({ type: showSign === "-" ? "minusSign" : "plusSign", value: showSign });
      if (this._style === "currency" && this._currency) {
        const symbol = this._display === "code" ? this._currency + " " : this._display === "name" ? "" : CURRENCY[this._currency] || this._currency + " ";
        if (symbol) parts.push({ type: "currency", value: symbol });
      }
      if (!Number.isFinite(n)) parts.push({ type: "infinity", value: "∞" });
      else {
        let suffix = "";
        if (this._style === "percent") n *= 100;
        if (this._notation === "compact") {
          const steps = [[1e12, "T", " trillion"], [1e9, "B", " billion"], [1e6, "M", " million"], [1e3, "K", " thousand"]];
          for (const [size, short, long] of steps) {
            if (n >= size) {
              n /= size; suffix = this._compact === "long" ? long : short;
              // One decimal for small leading numbers, as browsers show (1.2K but 12K).
              if (this._compactAuto) this._maxFracNow = n < 10 ? 1 : 0;
              break;
            }
          }
        }
        const keep = this._maxFrac;
        if (this._maxFracNow !== undefined) { this._maxFrac = this._maxFracNow; this._maxFracNow = undefined; }
        const digits = this._digits(n);
        this._maxFrac = keep;
        const [whole, frac] = digits.split(".");
        parts.push({ type: "integer", value: whole });
        if (frac) parts.push({ type: "decimal", value: "." }, { type: "fraction", value: frac });
        if (suffix) parts.push({ type: "compact", value: suffix });
      }
      if (this._style === "percent") parts.push({ type: "percentSign", value: "%" });
      if (this._style === "currency" && this._display === "name") parts.push({ type: "literal", value: " " }, { type: "currency", value: this._currency });
      if (this._style === "unit" && this._unit) {
        const unit = this._unitDisplay === "long" ? String(this._unit) + (Math.abs(Number(value)) === 1 ? "" : "s") : UNITS[this._unit] || String(this._unit);
        parts.push({ type: "literal", value: this._unitDisplay === "narrow" ? "" : " " }, { type: "unit", value: unit });
      }
      return parts;
    }
    format(value) { return this.formatToParts(value).map((p) => p.value).join(""); }
    formatRange(a, b) { return this.format(a) + "–" + this.format(b); }
    resolvedOptions() {
      return { locale: this._locale, numberingSystem: "latn", style: this._style, currency: this._currency, minimumIntegerDigits: this._minInt,
        minimumFractionDigits: this._minFrac, maximumFractionDigits: this._maxFrac, useGrouping: this._grouping ? "auto" : false, notation: this._notation, signDisplay: this._sign };
    }
  }
  base(NumberFormat);

  // ---- dates --------------------------------------------------------------------------------
  const MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
  const DAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
  const two = (n) => String(n).padStart(2, "0");
  const STYLES = {
    date: { full: { weekday: "long", year: "numeric", month: "long", day: "numeric" }, long: { year: "numeric", month: "long", day: "numeric" },
      medium: { year: "numeric", month: "short", day: "numeric" }, short: { year: "2-digit", month: "numeric", day: "numeric" } },
    time: { full: { hour: "numeric", minute: "2-digit", second: "2-digit", timeZoneName: "short" }, long: { hour: "numeric", minute: "2-digit", second: "2-digit", timeZoneName: "short" },
      medium: { hour: "numeric", minute: "2-digit", second: "2-digit" }, short: { hour: "numeric", minute: "2-digit" } },
  };
  class DateTimeFormat {
    constructor(locales, options) {
      const o = Object.assign({}, options);
      this._locale = pick(locales);
      this._zone = o.timeZone === undefined ? zone : String(o.timeZone);
      // Only UTC and the machine's own zone can be computed; anything else is shown as local.
      this._utc = /^(utc|gmt|etc\/utc|etc\/gmt)$/i.test(this._zone);
      if (o.dateStyle || o.timeStyle) Object.assign(o, o.dateStyle ? STYLES.date[o.dateStyle] : {}, o.timeStyle ? STYLES.time[o.timeStyle] : {});
      else if (!["weekday", "year", "month", "day", "hour", "minute", "second", "fractionalSecondDigits", "dayPeriod", "era", "timeZoneName"].some((k) => o[k] !== undefined)) {
        o.year = "numeric"; o.month = "numeric"; o.day = "numeric";
      }
      this._o = o;
      this._h12 = o.hour12 !== undefined ? !!o.hour12 : o.hourCycle ? /^h1[12]$/.test(o.hourCycle) : true;
    }
    _fields(date) {
      const d = date === undefined ? new Date() : date instanceof Date ? date : new Date(date);
      if (Number.isNaN(d.getTime())) throw new RangeError("Invalid time value");
      const u = this._utc;
      return { y: u ? d.getUTCFullYear() : d.getFullYear(), mo: u ? d.getUTCMonth() : d.getMonth(), d: u ? d.getUTCDate() : d.getDate(), wd: u ? d.getUTCDay() : d.getDay(),
        h: u ? d.getUTCHours() : d.getHours(), mi: u ? d.getUTCMinutes() : d.getMinutes(), s: u ? d.getUTCSeconds() : d.getSeconds(), ms: u ? d.getUTCMilliseconds() : d.getMilliseconds(),
        offset: u ? 0 : -d.getTimezoneOffset() };
    }
    formatToParts(date) {
      const f = this._fields(date), o = this._o, parts = [];
      const lit = (value) => { if (parts.length) parts.push({ type: "literal", value }); };
      const textual = o.month === "long" || o.month === "short" || o.month === "narrow";
      if (o.weekday) { parts.push({ type: "weekday", value: o.weekday === "long" ? DAYS[f.wd] : o.weekday === "narrow" ? DAYS[f.wd][0] : DAYS[f.wd].slice(0, 3) }); }
      const year = o.year ? (o.year === "2-digit" ? two(f.y % 100) : String(f.y)) : null;
      const day = o.day ? (o.day === "2-digit" ? two(f.d) : String(f.d)) : null;
      if (textual) {
        // "Monday, December 8, 2026"
        if (parts.length && (o.month || day)) lit(", ");
        parts.push({ type: "month", value: o.month === "long" ? MONTHS[f.mo] : o.month === "narrow" ? MONTHS[f.mo][0] : MONTHS[f.mo].slice(0, 3) });
        if (day) { lit(" "); parts.push({ type: "day", value: day }); }
        if (year) { lit(day ? ", " : " "); parts.push({ type: "year", value: year }); }
      } else if (o.month || day || year) {
        // "12/8/2026"
        if (parts.length) lit(", ");
        const start = parts.length;
        if (o.month) parts.push({ type: "month", value: o.month === "2-digit" ? two(f.mo + 1) : String(f.mo + 1) });
        if (day) { if (parts.length > start) parts.push({ type: "literal", value: "/" }); parts.push({ type: "day", value: day }); }
        if (year) { if (parts.length > start) parts.push({ type: "literal", value: "/" }); parts.push({ type: "year", value: year }); }
      }
      if (o.hour || o.minute || o.second) {
        if (parts.length) lit(textual && !o.dateStyle ? ", " : textual ? " at " : ", ");
        const start = parts.length;
        if (o.hour) {
          const h = this._h12 ? f.h % 12 || 12 : f.h;
          parts.push({ type: "hour", value: o.hour === "2-digit" || !this._h12 ? two(h) : String(h) });
        }
        if (o.minute) { if (parts.length > start) parts.push({ type: "literal", value: ":" }); parts.push({ type: "minute", value: o.hour ? two(f.mi) : o.minute === "2-digit" ? two(f.mi) : String(f.mi) }); }
        if (o.second) { if (parts.length > start) parts.push({ type: "literal", value: ":" }); parts.push({ type: "second", value: o.minute ? two(f.s) : o.second === "2-digit" ? two(f.s) : String(f.s) }); }
        if (o.fractionalSecondDigits) parts.push({ type: "literal", value: "." }, { type: "fractionalSecond", value: String(f.ms).padStart(3, "0").slice(0, o.fractionalSecondDigits) });
        if (o.hour && this._h12) parts.push({ type: "literal", value: " " }, { type: "dayPeriod", value: f.h < 12 ? "AM" : "PM" });
      }
      if (o.timeZoneName) {
        const sign = f.offset < 0 ? "-" : "+", abs = Math.abs(f.offset);
        const name = this._utc ? "UTC" : "GMT" + (abs ? sign + Math.floor(abs / 60) + (abs % 60 ? ":" + two(abs % 60) : "") : "");
        lit(" "); parts.push({ type: "timeZoneName", value: name });
      }
      return parts;
    }
    format(date) { return this.formatToParts(date).map((p) => p.value).join(""); }
    formatRange(a, b) { return this.format(a) + " – " + this.format(b); }
    formatRangeToParts(a, b) { return this.formatToParts(a).map((p) => Object.assign({ source: "startRange" }, p)).concat([{ type: "literal", value: " – ", source: "shared" }], this.formatToParts(b).map((p) => Object.assign({ source: "endRange" }, p))); }
    resolvedOptions() {
      const o = this._o, out = { locale: this._locale, calendar: "gregory", numberingSystem: "latn", timeZone: this._zone };
      if (o.hour) { out.hourCycle = this._h12 ? "h12" : "h23"; out.hour12 = this._h12; }
      for (const k of ["weekday", "era", "year", "month", "day", "hour", "minute", "second", "timeZoneName", "dateStyle", "timeStyle"]) if (o[k] !== undefined) out[k] = o[k];
      return out;
    }
  }
  base(DateTimeFormat);

  // ---- plurals, relative time, lists --------------------------------------------------------
  class PluralRules {
    constructor(locales, options) { this._locale = pick(locales); this._type = (options && options.type) || "cardinal"; }
    select(n) {
      n = Number(n);
      if (this._type === "ordinal") {
        const ten = n % 10, hundred = n % 100;
        return ten === 1 && hundred !== 11 ? "one" : ten === 2 && hundred !== 12 ? "two" : ten === 3 && hundred !== 13 ? "few" : "other";
      }
      return n === 1 ? "one" : "other";
    }
    selectRange(a, b) { return this.select(b); }
    resolvedOptions() { return { locale: this._locale, type: this._type, pluralCategories: this._type === "ordinal" ? ["few", "one", "two", "other"] : ["one", "other"], minimumIntegerDigits: 1, minimumFractionDigits: 0, maximumFractionDigits: 3 }; }
  }
  base(PluralRules);
  const SHORT_UNIT = { second: "sec.", minute: "min.", hour: "hr.", day: "day", week: "wk.", month: "mo.", quarter: "qtr.", year: "yr." };
  class RelativeTimeFormat {
    constructor(locales, options) { const o = options || {}; this._locale = pick(locales); this._numeric = o.numeric || "always"; this._style = o.style || "long"; }
    formatToParts(value, unit) {
      value = Number(value);
      unit = String(unit).replace(/s$/, "");
      if (!(unit in SHORT_UNIT)) throw new RangeError("Invalid unit argument for format() '" + unit + "'");
      if (this._numeric === "auto") {
        const words = { day: { "-1": "yesterday", 0: "today", 1: "tomorrow" }, second: { 0: "now" } }[unit];
        const word = words ? words[value] : value === 0 ? "this " + unit : value === 1 ? "next " + unit : value === -1 ? "last " + unit : undefined;
        if (word !== undefined) return [{ type: "literal", value: word }];
      }
      const abs = Math.abs(value), past = value < 0 || Object.is(value, -0);
      const name = this._style === "long" ? unit + (abs === 1 ? "" : "s") : SHORT_UNIT[unit] === "day" ? (abs === 1 ? "day" : "days") : SHORT_UNIT[unit];
      const number = new NumberFormat(this._locale).format(abs);
      return past ? [{ type: "integer", value: number, unit }, { type: "literal", value: " " + name + " ago" }] : [{ type: "literal", value: "in " }, { type: "integer", value: number, unit }, { type: "literal", value: " " + name }];
    }
    format(value, unit) { return this.formatToParts(value, unit).map((p) => p.value).join(""); }
    resolvedOptions() { return { locale: this._locale, style: this._style, numeric: this._numeric, numberingSystem: "latn" }; }
  }
  base(RelativeTimeFormat);
  class ListFormat {
    constructor(locales, options) { const o = options || {}; this._locale = pick(locales); this._type = o.type || "conjunction"; this._style = o.style || "long"; }
    formatToParts(list) {
      const items = Array.from(list, String), parts = [];
      const word = this._type === "disjunction" ? "or" : this._type === "unit" ? "" : this._style === "long" ? "and" : this._style === "short" ? "&" : "";
      items.forEach((item, i) => {
        if (i > 0) {
          const last = i === items.length - 1;
          parts.push({ type: "literal", value: last && word ? (items.length > 2 ? ", " : " ") + word + " " : this._type === "unit" && this._style === "narrow" ? " " : ", " });
        }
        parts.push({ type: "element", value: item });
      });
      return parts;
    }
    format(list) { return this.formatToParts(list).map((p) => p.value).join(""); }
    resolvedOptions() { return { locale: this._locale, type: this._type, style: this._style }; }
  }
  base(ListFormat);

  // ---- comparing and cutting up text --------------------------------------------------------
  const strip = (s) => s.normalize("NFD").replace(/[̀-ͯ]/g, "");
  class Collator {
    constructor(locales, options) {
      const o = options || {};
      this._locale = pick(locales); this._sensitivity = o.sensitivity || "variant"; this._numeric = !!o.numeric; this._ignorePunctuation = !!o.ignorePunctuation; this._usage = o.usage || "sort";
      this.compare = this.compare.bind(this);
    }
    _key(s) {
      s = String(s);
      if (this._ignorePunctuation) s = s.replace(/[\p{P}\s]/gu, "");
      if (this._sensitivity === "base") return strip(s).toLowerCase();
      if (this._sensitivity === "accent") return s.toLowerCase();
      if (this._sensitivity === "case") return strip(s);
      return s;
    }
    compare(a, b) {
      a = String(a); b = String(b);
      const ka = this._key(a), kb = this._key(b);
      if (this._numeric) {
        const pa = ka.split(/(\d+)/), pb = kb.split(/(\d+)/);
        for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
          const x = pa[i] || "", y = pb[i] || "";
          if (x === y) continue;
          if (/^\d+$/.test(x) && /^\d+$/.test(y)) return Number(x) < Number(y) ? -1 : 1;
          return this._text(x, y);
        }
        return 0;
      }
      return this._text(ka, kb);
    }
    // Letters sort without regard to case or accents first; those only break ties.
    _text(a, b) {
      const la = strip(a).toLowerCase(), lb = strip(b).toLowerCase();
      if (la !== lb) return la < lb ? -1 : 1;
      if (this._sensitivity === "base") return 0;
      return a === b ? 0 : a.toLowerCase() === b.toLowerCase() ? (a > b ? -1 : 1) : a < b ? -1 : 1;
    }
    resolvedOptions() { return { locale: this._locale, usage: this._usage, sensitivity: this._sensitivity, ignorePunctuation: this._ignorePunctuation, collation: "default", numeric: this._numeric, caseFirst: "false" }; }
  }
  base(Collator);
  class Segmenter {
    constructor(locales, options) { this._locale = pick(locales); this._granularity = (options && options.granularity) || "grapheme"; }
    segment(input) {
      input = String(input);
      const pattern = this._granularity === "word" ? /[\p{L}\p{N}_'’]+|\s+|[^\p{L}\p{N}_\s]/gu
        : this._granularity === "sentence" ? /[^.!?]*[.!?]+\s*|[^.!?]+$/g
          // A base character with the marks, joiners and modifiers that belong to it.
          : /\P{M}(?:\p{M}|‍\P{M}|[︎️]|[\u{1f3fb}-\u{1f3ff}])*/gu;
      const word = this._granularity === "word";
      const segments = [];
      for (const m of input.matchAll(pattern)) {
        const entry = { segment: m[0], index: m.index, input };
        if (word) entry.isWordLike = /[\p{L}\p{N}]/u.test(m[0]);
        segments.push(entry);
      }
      return {
        [Symbol.iterator]() { return segments[Symbol.iterator](); },
        containing(index) { index = index || 0; return segments.find((s) => index >= s.index && index < s.index + s.segment.length); },
      };
    }
    resolvedOptions() { return { locale: this._locale, granularity: this._granularity }; }
  }
  base(Segmenter);
  class DisplayNames {
    constructor(locales, options) { this._locale = pick(locales); this._type = (options && options.type) || "language"; this._fallback = (options && options.fallback) || "code"; }
    of(code) { return this._fallback === "none" ? undefined : String(code); }
    resolvedOptions() { return { locale: this._locale, type: this._type, style: "long", fallback: this._fallback }; }
  }
  base(DisplayNames);
  class Locale {
    constructor(tag, options) {
      const text = canonical(typeof tag === "string" ? tag : tag.toString());
      const parts = text.split("-");
      this.language = (options && options.language) || parts[0];
      this.script = (options && options.script) || parts.find((p, i) => i > 0 && p.length === 4);
      this.region = (options && options.region) || parts.find((p, i) => i > 0 && (p.length === 2 || /^\d{3}$/.test(p)));
      this.baseName = [this.language, this.script, this.region].filter(Boolean).join("-");
      this.calendar = options && options.calendar; this.hourCycle = options && options.hourCycle; this.numberingSystem = options && options.numberingSystem;
    }
    maximize() { return new Locale(this.region ? this.baseName : this.language + "-" + (this.language === "en" ? "US" : this.language.toUpperCase())); }
    minimize() { return new Locale(this.language); }
    toString() { return this.baseName; }
    get textInfo() { return { direction: /^(ar|he|fa|ur|yi|ps|sd|ug|dv)$/.test(this.language) ? "rtl" : "ltr" }; }
    getTextInfo() { return this.textInfo; }
    get weekInfo() { return { firstDay: 7, weekend: [6, 7], minimalDays: 1 }; }
    getWeekInfo() { return this.weekInfo; }
  }
  Object.defineProperty(Locale.prototype, Symbol.toStringTag, { value: "Intl.Locale", configurable: true });

  const Intl = Object.assign({}, published, { Locale, getCanonicalLocales,
    supportedValuesOf(key) { return key === "timeZone" ? ["UTC", zone].filter((v, i, a) => a.indexOf(v) === i) : key === "currency" ? Object.keys(CURRENCY) : key === "unit" ? Object.keys(UNITS) : key === "calendar" ? ["gregory"] : key === "numberingSystem" ? ["latn"] : []; } });
  Object.defineProperty(Intl, Symbol.toStringTag, { value: "Intl", configurable: true });
  Object.defineProperty(global, "Intl", { value: Intl, writable: true, configurable: true, enumerable: false });

  // The methods on dates, numbers and strings that are defined in terms of Intl.
  const method = (proto, name, fn) => Object.defineProperty(proto, name, { value: fn, writable: true, configurable: true, enumerable: false });
  method(Date.prototype, "toLocaleString", function (locales, options) {
    const o = Object.assign({}, options);
    if (!["weekday", "year", "month", "day", "hour", "minute", "second", "dateStyle", "timeStyle"].some((k) => o[k] !== undefined)) Object.assign(o, { year: "numeric", month: "numeric", day: "numeric", hour: "numeric", minute: "2-digit", second: "2-digit" });
    return new DateTimeFormat(locales, o).format(this);
  });
  method(Date.prototype, "toLocaleDateString", function (locales, options) {
    const o = Object.assign({}, options);
    if (!["weekday", "year", "month", "day", "dateStyle"].some((k) => o[k] !== undefined)) Object.assign(o, { year: "numeric", month: "numeric", day: "numeric" });
    return new DateTimeFormat(locales, o).format(this);
  });
  method(Date.prototype, "toLocaleTimeString", function (locales, options) {
    const o = Object.assign({}, options);
    if (!["hour", "minute", "second", "timeStyle"].some((k) => o[k] !== undefined)) Object.assign(o, { hour: "numeric", minute: "2-digit", second: "2-digit" });
    return new DateTimeFormat(locales, o).format(this);
  });
  method(Number.prototype, "toLocaleString", function (locales, options) { return new NumberFormat(locales, options).format(this.valueOf()); });
  if (typeof BigInt === "function") method(BigInt.prototype, "toLocaleString", function (locales, options) { return new NumberFormat(locales, options).format(this.valueOf()); });
  method(String.prototype, "localeCompare", function (other, locales, options) { return new Collator(locales, options).compare(String(this), other); });
  method(Array.prototype, "toLocaleString", function (locales, options) { return Array.prototype.map.call(this, (v) => (v === null || v === undefined ? "" : v.toLocaleString(locales, options))).join(","); });
})(globalThis);
