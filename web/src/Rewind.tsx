import { useEffect, useState, type ReactNode } from "react";

type Ranked = { name: string; count: number };
type Recap = {
  year: number;
  years: number[];
  runs: number;
  completed_runs: number;
  failed_runs: number;
  prs_reviewed: number;
  findings: number;
  clean_runs: number;
  severities: Record<string, number>;
  tokens: number;
  measured_runs: number;
  run_seconds: number;
  top_repositories: Ranked[];
  top_models: Ranked[];
  top_files: Ranked[];
  months: number[];
  busiest_day: { date: string; count: number } | null;
  peak_hour: number | null;
  active_days: number;
  longest_streak: number;
};
type Slide = { key: string; kicker: string; big: string; text: string; extra?: ReactNode };

const num = (n: number) => n.toLocaleString("en");
const short = (n: number) =>
  new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 }).format(n);
const plural = (n: number, word: string) => `${num(n)} ${word}${n === 1 ? "" : "s"}`;
const duration = (s: number) =>
  s >= 3600 ? `${(s / 3600).toFixed(1)} h` : s >= 60 ? `${Math.round(s / 60)} min` : `${s} s`;
const day = (iso: string) =>
  new Date(`${iso}T12:00:00Z`).toLocaleDateString("en", { month: "long", day: "numeric", timeZone: "UTC" });

const persona = (hour: number) =>
  hour < 5 ? "Night owl" : hour < 12 ? "Early bird" : hour < 18 ? "Afternoon shipper" : "Evening reviewer";

function Ranking({ items }: { items: Ranked[] }) {
  return (
    <ol className="rewind-rank">
      {items.map((i) => (
        <li key={i.name}>
          <span title={i.name}>{i.name}</span>
          <b>{num(i.count)}</b>
        </li>
      ))}
    </ol>
  );
}

function slidesFor(r: Recap): Slide[] {
  const severities = ["critical", "high", "medium", "low", "info"].filter((s) => r.severities[s]);
  const peakMonth = Math.max(...r.months);
  const slides: (Slide | false)[] = [
    {
      key: "intro",
      kicker: "Diffrook Rewind",
      big: String(r.year),
      text: `${plural(r.runs, "run")} later, here is what your automations got up to.`,
    },
    {
      key: "volume",
      kicker: "You kept busy",
      big: num(r.completed_runs),
      text: `completed runs, covering ${plural(r.prs_reviewed, "pull request")}.`,
      extra: (
        <div className="rewind-months" aria-label="Completed runs per month">
          {r.months.map((n, i) => (
            <div key={i} title={`${n}`}>
              <i style={{ height: `${peakMonth ? (n / peakMonth) * 100 : 0}%` }} />
              <small>{"JFMAMJJASOND"[i]}</small>
            </div>
          ))}
        </div>
      ),
    },
    {
      key: "findings",
      kicker: "Caught in review",
      big: num(r.findings),
      text: `${r.findings === 1 ? "finding" : "findings"}. ${plural(r.clean_runs, "run")} came back clean.`,
      extra: severities.length > 0 && (
        <Ranking items={severities.map((s) => ({ name: s, count: r.severities[s] }))} />
      ),
    },
    r.top_repositories.length > 0 && {
      key: "repos",
      kicker: "Your top repository",
      big: r.top_repositories[0].name.split("/").pop()!,
      text: "Where Diffrook spent most of its year.",
      extra: <Ranking items={r.top_repositories} />,
    },
    r.top_files.length > 0 && {
      key: "files",
      kicker: "The usual suspect",
      big: r.top_files[0].name.split("/").pop()!,
      text: `The file that drew the most findings, in ${r.top_files[0].name.split(": ")[0]}.`,
      extra: <Ranking items={r.top_files} />,
    },
    r.busiest_day !== null &&
      r.peak_hour !== null && {
        key: "rhythm",
        kicker: "Your rhythm",
        big: persona(r.peak_hour),
        text: `Most runs finished around ${String(r.peak_hour).padStart(2, "0")}:00. Your biggest day was ${day(r.busiest_day.date)} with ${plural(r.busiest_day.count, "run")}. Longest streak: ${plural(r.longest_streak, "day")}.`,
      },
    r.measured_runs > 0 && {
      key: "engine",
      kicker: "Under the hood",
      big: short(r.tokens),
      text: `tokens, measured in ${num(r.measured_runs)} of ${plural(r.runs, "run")}. ${duration(r.run_seconds)} of completed run time.`,
      extra: r.top_models.length > 0 && <Ranking items={r.top_models} />,
    },
    {
      key: "summary",
      kicker: `${r.year} in one card`,
      big: num(r.findings),
      text: r.findings === 1 ? "finding before it could bite." : "findings raised before merge day.",
      extra: <Ranking items={totals(r)} />,
    },
  ];
  return slides.filter(Boolean) as Slide[];
}

// Totals only: the saved image must be safe to post from a private instance.
const totals = (r: Recap): Ranked[] => [
  { name: "Completed runs", count: r.completed_runs },
  { name: "Pull requests", count: r.prs_reviewed },
  { name: "Active days", count: r.active_days },
  { name: "Longest streak (days)", count: r.longest_streak },
];

function savePng(r: Recap) {
  const canvas = document.createElement("canvas");
  canvas.width = 1080;
  canvas.height = 1350;
  const c = canvas.getContext("2d")!;
  const fill = c.createLinearGradient(0, 0, 1080, 1350);
  fill.addColorStop(0, "#1e4ecb");
  fill.addColorStop(1, "#111827");
  c.fillStyle = fill;
  c.fillRect(0, 0, 1080, 1350);
  const text = (value: string, x: number, y: number, size: number, weight = 700) => {
    c.font = `${weight} ${size}px "DM Sans", sans-serif`;
    c.fillText(value, x, y);
  };
  c.fillStyle = "#fff";
  text(`Diffrook Rewind ${r.year}`, 90, 150, 56);
  text(num(r.findings), 90, 460, 220);
  text(r.findings === 1 ? "finding" : "findings", 90, 540, 56, 500);
  totals(r).forEach((t, i) => {
    text(t.name, 90, 720 + i * 130, 44, 500);
    c.textAlign = "right";
    text(num(t.count), 990, 720 + i * 130, 72);
    c.textAlign = "left";
  });
  text("diffrook.dev", 90, 1270, 36, 500);
  const link = document.createElement("a");
  link.href = canvas.toDataURL("image/png");
  link.download = `diffrook-rewind-${r.year}.png`;
  link.click();
}

export default function Rewind({ load }: { load: (path: string) => Promise<any> }) {
  const [year, setYear] = useState(() => new Date().getFullYear()),
    [recap, setRecap] = useState<Recap | null>(null),
    [error, setError] = useState(""),
    [index, setIndex] = useState(0);
  useEffect(() => {
    let stale = false;
    setRecap(null);
    setError("");
    setIndex(0);
    const zone = Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC";
    load(`/rewind?year=${year}&timezone=${encodeURIComponent(zone)}`)
      .then((r) => !stale && setRecap(r))
      .catch((e: Error) => !stale && setError(e.message));
    return () => {
      stale = true;
    };
  }, [year, load]);

  const slides = recap && recap.runs > 0 ? slidesFor(recap) : [];
  const at = Math.min(index, Math.max(slides.length - 1, 0));
  const slide = slides[at];
  const move = (by: number) => setIndex(Math.max(0, Math.min(slides.length - 1, at + by)));
  const years = [...new Set([year, ...(recap?.years ?? [])])].sort((a, b) => b - a);

  return (
    <>
      <div className="page-head">
        <div>
          <div className="eyebrow">YOUR YEAR IN REVIEW</div>
          <h1>Rewind</h1>
          <p>Computed on this instance from your stored runs.</p>
        </div>
        <select
          className="rewind-year"
          aria-label="Year"
          value={year}
          onChange={(e) => setYear(Number(e.target.value))}
        >
          {years.map((y) => (
            <option key={y}>{y}</option>
          ))}
        </select>
      </div>
      {error && <p role="alert">{error}</p>}
      {!error && !recap && <p role="status">Rewinding…</p>}
      {recap && !slide && <p role="status">No finished runs in {year} yet.</p>}
      {recap && slide && (
        <section
          className="rewind"
          tabIndex={0}
          aria-label="Rewind story. Use the arrow keys to move between cards."
          onKeyDown={(e) => {
            if (e.key === "ArrowRight") move(1);
            if (e.key === "ArrowLeft") move(-1);
          }}
        >
          <div className="rewind-progress">
            {slides.map((s, i) => (
              <button
                key={s.key}
                className={i <= at ? "seen" : ""}
                aria-label={`Card ${i + 1} of ${slides.length}`}
                aria-current={i === at}
                onClick={() => setIndex(i)}
              />
            ))}
          </div>
          <article key={slide.key} className={`rewind-card rewind-${slide.key}`} aria-live="polite">
            <span>{slide.kicker}</span>
            <strong className={slide.big.length > 9 ? "long" : ""}>{slide.big}</strong>
            <p>{slide.text}</p>
            {slide.extra}
          </article>
          <div className="rewind-controls">
            <button className="btn secondary" onClick={() => move(-1)} disabled={at === 0}>
              Back
            </button>
            {at === slides.length - 1 ? (
              <button className="btn primary" onClick={() => savePng(recap)}>
                Save image
              </button>
            ) : (
              <button className="btn primary" onClick={() => move(1)}>
                Next
              </button>
            )}
          </div>
        </section>
      )}
    </>
  );
}
