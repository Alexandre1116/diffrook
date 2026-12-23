import { Fragment, useEffect, useRef, useState, type ReactNode, type Ref, type SVGProps } from "react";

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
  hours: number[];
  active_days: number;
  longest_streak: number;
};
type Slide = { key: string; body: ReactNode };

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

const MONTHS = Array.from({ length: 12 }, (_, i) =>
  new Date(Date.UTC(2026, i, 1)).toLocaleDateString("en", { month: "long", timeZone: "UTC" }),
);
const SEVERITIES: [string, string][] = [
  ["critical", "#b3002d"],
  ["high", "#ff4a1c"],
  ["medium", "#ffb800"],
  ["low", "#12a594"],
  ["info", "#2438ff"],
];
const MODEL_COLORS = ["#5dffb0", "#ffc21a", "#ff7a4d", "#8fa2ff", "#f6efe0"];

// Numerals are drawn as strokes, not set in a font: the app ships no web fonts,
// and strokes can be layered into stripes. Each entry is [width, centre line]
// on a 120 unit tall grid.
const GLYPHS: Record<string, [number, string]> = {
  "0": [66, "M33 0A33 33 0 0 1 66 33V87A33 33 0 0 1 0 87V33A33 33 0 0 1 33 0Z"],
  "1": [26, "M0 0H26V120"],
  "2": [66, "M0 33A33 33 0 0 1 66 33A33 33 0 0 1 33 66A33 33 0 0 0 0 99V120H66"],
  "3": [66, "M0 0H36A30 30 0 0 1 36 60H14M36 60A30 30 0 0 1 36 120H0"],
  "4": [66, "M0 0V78H66M50 36V120"],
  "5": [66, "M62 0H0V52H32A34 34 0 0 1 32 120H0"],
  "6": [66, "M58 0H33A33 33 0 0 0 0 33V87A33 33 0 0 0 66 87A33 33 0 0 0 33 54H0"],
  "7": [66, "M0 0H66V24C66 62 26 66 26 120"],
  "8": [66, "M30 0H36A28 28 0 0 1 36 56H30A28 28 0 0 1 30 0ZM32 56H34A32 32 0 0 1 34 120H32A32 32 0 0 1 32 56Z"],
  "9": [66, "M8 120H33A33 33 0 0 0 66 87V33A33 33 0 0 0 0 33A33 33 0 0 0 33 66H66"],
  ",": [0, "M0 120V138"],
  ".": [0, "M0 120h.01"],
  K: [62, "M0 0V120M62 0V12A48 48 0 0 1 14 60H0M14 60A48 48 0 0 1 62 108V120"],
  M: [84, "M0 120V0H84V120M42 0V84"],
  B: [66, "M0 0H34A28 28 0 0 1 34 56H0M34 56A32 32 0 0 1 34 120H0Z"],
  T: [66, "M0 0H66M33 0V120"],
};
const STROKE = 34;
type Layer = [width: number, color: string];

/** Block numerals that scale to the box they are given. */
function Digits({
  value,
  layers = [[STROKE, "currentColor"]],
  ...rest
}: { value: string; layers?: Layer[] } & SVGProps<SVGSVGElement>) {
  let x = 0;
  const placed = [...value].map((char) => {
    const [width, d] = GLYPHS[char] ?? [0, ""];
    const at = x;
    x += width + STROKE + 10;
    return { at, d };
  });
  const edge = STROKE / 2;
  return (
    <svg
      role="img"
      aria-label={value}
      viewBox={`${-edge} ${-edge} ${x - 10} ${120 + STROKE + (value.includes(",") ? 18 : 0)}`}
      preserveAspectRatio="xMinYMid meet"
      {...rest}
    >
      {layers.map(([width, color], l) => (
        <g key={l} fill="none" stroke={color} strokeWidth={width} strokeLinecap="square">
          {placed.map((g, i) => (
            <path key={i} className="rewind-stroke" pathLength={1} d={g.d} transform={`translate(${g.at} 0)`} />
          ))}
        </g>
      ))}
    </svg>
  );
}

/** Lets long repository and file names wrap at separators and camelCase humps first. */
const breakable = (name: string) =>
  name.split(/(?<=[-_./])|(?<=[a-z])(?=[A-Z])/).map((part, i) => (
    <Fragment key={i}>
      {i > 0 && <wbr />}
      {part}
    </Fragment>
  ));

/** One line when it fits, never below a readable size; CSS clamps the rest. */
const nameSize = (name: string, max: number) => ({
  fontSize: `${Math.max(7, Math.min(max, 128 / name.length))}cqi`,
});

const splitFile = (name: string) => {
  const cut = name.indexOf(": ");
  const path = cut < 0 ? name : name.slice(cut + 2);
  return { repo: cut < 0 ? "" : name.slice(0, cut), path, file: path.split("/").pop() || path };
};

function Skyline({ months }: { months: number[] }) {
  const peak = Math.max(...months, 1);
  return (
    <div
      className="rewind-skyline"
      role="img"
      aria-label={`Completed runs per month: ${months.map((n, i) => `${MONTHS[i]} ${num(n)}`).join(", ")}`}
    >
      {months.map((n, i) => (
        <div key={i} className={n === peak ? "peak" : n ? "" : "none"}>
          <span>
            <b>{n > 999 ? short(n) : n}</b>
            {n > 0 && <i style={{ height: `calc((100% - 20px) * ${n / peak})`, animationDelay: `${i * 45}ms` }} />}
          </span>
          <small>{MONTHS[i][0]}</small>
        </div>
      ))}
    </div>
  );
}

const EYE = "M4 130C90 34 170 6 240 6S390 34 476 130C390 226 310 254 240 254S90 226 4 130Z";

/** The Diffrook eye; its iris is the severity split. */
function Eye({ recap: r }: { recap: Recap }) {
  const known = SEVERITIES.reduce((sum, [s]) => sum + (r.severities[s] ?? 0), 0);
  let from = 0;
  return (
    <svg className="rewind-eye" viewBox="0 0 480 260" role="img" aria-label={plural(r.findings, "finding")}>
      <path d={EYE} fill="#fff" stroke="#1d0613" strokeWidth="8" strokeLinejoin="round" />
      <g fill="none" strokeWidth="34" transform="rotate(-90 240 130)">
        <circle cx="240" cy="130" r="99" stroke="#12a594" />
        {SEVERITIES.map(([s, color]) => {
          const share = (r.severities[s] ?? 0) / (known || 1);
          const start = from;
          from += share;
          return (
            share > 0 && (
              <circle
                key={s}
                cx="240"
                cy="130"
                r="99"
                stroke={color}
                pathLength={1}
                strokeDasharray={`${share} ${1 - share}`}
                strokeDashoffset={-start}
              />
            )
          );
        })}
      </g>
      <circle cx="240" cy="130" r="83" fill="#1d0613" />
      <Digits
        value={r.findings > 9999 ? short(r.findings) : num(r.findings)}
        x="176"
        y="90"
        width="128"
        height="80"
        color="#fff"
        preserveAspectRatio="xMidYMid meet"
        aria-hidden
      />
    </svg>
  );
}

function Suspect() {
  return (
    <svg className="rewind-suspect" viewBox="0 0 200 190" aria-hidden="true">
      <path d="M22 200V26A18 18 0 0 1 40 8H132L178 54V200Z" fill="#fffaf0" stroke="#1c1300" strokeWidth="7" />
      <path d="M132 8V54H178Z" fill="#ff4a1c" stroke="#1c1300" strokeWidth="7" strokeLinejoin="round" />
      <path d="M46 38H104M46 146H120M46 166H150" stroke="#1c1300" strokeWidth="8" opacity=".22" />
      <g className="rewind-look">
        <circle cx="74" cy="92" r="24" fill="#fff" stroke="#1c1300" strokeWidth="7" />
        <circle cx="128" cy="92" r="24" fill="#fff" stroke="#1c1300" strokeWidth="7" />
        <g className="rewind-pupils" fill="#1c1300">
          <circle cx="83" cy="96" r="10" />
          <circle cx="137" cy="96" r="10" />
        </g>
      </g>
      <path d="M50 58L88 66M152 58L114 66" stroke="#1c1300" strokeWidth="8" strokeLinecap="round" />
    </svg>
  );
}

/** 24 hour dial: midnight on top, one ray per hour. */
function Dial({ hours, peak }: { hours: number[]; peak: number }) {
  const most = Math.max(...hours, 1);
  const daytime = peak >= 6 && peak < 19;
  return (
    <svg
      className="rewind-dial"
      viewBox="-150 -150 300 300"
      role="img"
      aria-label={`Completed runs by hour of day, busiest at ${String(peak).padStart(2, "0")}:00`}
    >
      <circle r="124" fill="none" stroke="#ffffff24" strokeWidth="1.5" />
      {hours.map((n, h) => (
        <g key={h} transform={`rotate(${h * 15})`}>
          <path d="M0 -58V-62" stroke="#ffffff59" strokeWidth="13" />
          {n > 0 && (
            <path
              className="rewind-stroke"
              pathLength={1}
              d={`M0 -58V${-62 - (n / most) * 60}`}
              stroke={h === peak ? "#ffd84d" : "#ff6a3d"}
              strokeWidth="13"
            />
          )}
        </g>
      ))}
      {daytime ? (
        <circle r="30" fill="#ffd84d" />
      ) : (
        <path d="M8 -32A32 32 0 1 0 32 8A26 26 0 0 1 8 -32Z" fill="#ffd84d" />
      )}
      <g fill="#fff" fontSize="14" fontWeight="700" textAnchor="middle">
        <text y="-132">00</text>
        <text x="138" y="5">06</text>
        <text y="143">12</text>
        <text x="-138" y="5">18</text>
      </g>
    </svg>
  );
}

/** Splits 100 tokens by model share, largest remainder first so they add up. */
function tokenGrid(models: Ranked[]): number[] {
  const sum = models.reduce((n, m) => n + m.count, 0);
  const exact = models.map((m) => (m.count / sum) * 100);
  const cells = exact.map(Math.floor);
  const order = exact.map((v, i) => [v - cells[i], i]).sort((a, b) => b[0] - a[0]);
  for (let i = 0, left = 100 - cells.reduce((a, b) => a + b, 0); i < left; i++) cells[order[i][1]]++;
  return cells.flatMap((n, model) => Array<number>(n).fill(model));
}

// Totals only: the saved image must be safe to post from a private instance.
// It is serialised as it stands, so everything here uses attributes, not CSS.
function Poster({ recap: r, ref }: { recap: Recap; ref: Ref<SVGSVGElement> }) {
  const tile = (x: number, w: number, value: number, label: string, bg: string, ink: string) => (
    <g>
      <rect x={x} y="900" width={w} height="350" fill={bg} />
      <Digits value={num(value)} x={x + 44} y="950" width={w - 88} height="150" color={ink} />
      <text x={x + 44} y="1196" fontSize="38" fill={ink}>{label}</text>
    </g>
  );
  const s = (n: number) => (n === 1 ? "" : "s");
  return (
    <svg
      ref={ref}
      className="rewind-poster"
      viewBox="0 0 1080 1350"
      role="img"
      aria-label={`${r.year}: ${plural(r.findings, "finding")}, ${plural(r.completed_runs, "completed run")}, ${plural(r.prs_reviewed, "pull request")}, ${plural(r.active_days, "active day")}, longest streak ${plural(r.longest_streak, "day")}`}
      fontFamily='system-ui, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif'
      fontWeight="800"
    >
      <rect width="1080" height="1350" fill="#0d0b12" />
      <rect width="1080" height="480" fill="#ff4a1c" />
      <text x="60" y="98" fontSize="50" fill="#1a0800">Diffrook Rewind</text>
      <path d="M978 58L938 82L978 106ZM1020 58L980 82L1020 106Z" fill="#1a0800" />
      <Digits
        value={String(r.year)}
        layers={[[34, "#1a0800"], [22, "#fff3dc"], [9, "#ff4a1c"]]}
        x="60"
        y="128"
        width="960"
        height="284"
      />
      <rect y="480" width="600" height="420" fill="#ffa9cf" />
      <g transform="translate(400 512) scale(.32)">
        <path d={EYE} fill="#fff" stroke="#1d0613" strokeWidth="16" />
        <circle cx="240" cy="130" r="99" fill="#ff4a1c" />
        <circle cx="240" cy="130" r="58" fill="#1d0613" />
      </g>
      <Digits value={num(r.findings)} x="54" y="604" width="492" height="180" color="#1d0613" />
      <text x="54" y="850" fontSize="44" fill="#1d0613">{`finding${s(r.findings)}`}</text>
      <path d="M600 900V440H696V480H792V440H888V480H984V440H1080V900Z" fill="#d2ff3c" />
      <Digits value={num(r.completed_runs)} x="650" y="604" width="380" height="180" color="#141a00" />
      <text x="650" y="850" fontSize="44" fill="#141a00">{`completed run${s(r.completed_runs)}`}</text>
      {tile(0, 380, r.prs_reviewed, `pull request${s(r.prs_reviewed)}`, "#2438ff", "#fff")}
      {tile(380, 350, r.active_days, `active day${s(r.active_days)}`, "#ffc21a", "#1c1300")}
      {tile(730, 350, r.longest_streak, "day streak", "#2a1040", "#ff8a5c")}
      <text x="60" y="1315" fontSize="38" fill="#fff3dc">diffrook.dev</text>
    </svg>
  );
}

function savePng(svg: SVGSVGElement, year: number) {
  const copy = svg.cloneNode(true) as SVGSVGElement;
  copy.setAttribute("width", "1080");
  copy.setAttribute("height", "1350");
  const image = new Image();
  image.onload = () => {
    const canvas = document.createElement("canvas");
    canvas.width = 1080;
    canvas.height = 1350;
    canvas.getContext("2d")!.drawImage(image, 0, 0, 1080, 1350);
    const link = document.createElement("a");
    link.href = canvas.toDataURL("image/png");
    link.download = `diffrook-rewind-${year}.png`;
    link.click();
  };
  image.src = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(new XMLSerializer().serializeToString(copy))}`;
}

function slidesFor(r: Recap, poster: Ref<SVGSVGElement>): Slide[] {
  const peakMonth = r.months.indexOf(Math.max(...r.months));
  const onePeak = r.months.lastIndexOf(r.months[peakMonth]) === peakMonth;
  const [repo, ...otherRepos] = r.top_repositories;
  const [suspect, ...otherFiles] = r.top_files.map((f) => ({ ...splitFile(f.name), name: f.name, count: f.count }));
  const year = String(r.year);
  const slides: (Slide | false)[] = [
    {
      key: "intro",
      body: (
        <>
          <h2>Diffrook Rewind</h2>
          <div className="rewind-year-art" role="img" aria-label={year}>
            {[year.slice(0, 2), year.slice(2)].map((half, i) => (
              <Digits
                key={i}
                value={half}
                layers={[[34, "#1a0800"], [22, "#fff3dc"], [9, "#ff4a1c"]]}
                preserveAspectRatio={i ? "xMaxYMid meet" : "xMinYMid meet"}
                aria-hidden
              />
            ))}
          </div>
          <p>{plural(r.runs, "run")} later, here is what your automations got up to.</p>
        </>
      ),
    },
    {
      key: "volume",
      body: (
        <>
          <h2>You kept busy</h2>
          <Digits className="rewind-number" value={num(r.completed_runs)} />
          <p>
            completed {r.completed_runs === 1 ? "run" : "runs"}, covering {plural(r.prs_reviewed, "pull request")}.
            {r.completed_runs > 1 && onePeak && ` ${MONTHS[peakMonth]} stood tallest.`}
          </p>
          <Skyline months={r.months} />
        </>
      ),
    },
    {
      key: "findings",
      body: (
        <>
          <h2>Caught in review</h2>
          <Eye recap={r} />
          <p className="rewind-loud">{r.findings === 1 ? "finding" : "findings"} spotted</p>
          <p>{plural(r.clean_runs, "run")} came back clean.</p>
          {r.findings > 0 && (
            <ul className="rewind-severities">
              {SEVERITIES.map(([s, color]) => (
                <li key={s}>
                  <i style={{ background: color }} />
                  <b>{short(r.severities[s] ?? 0)}</b>
                  {s}
                </li>
              ))}
            </ul>
          )}
        </>
      ),
    },
    repo && {
      key: "repos",
      body: (
        <>
          <h2>Your top repository</h2>
          <strong className="rewind-name" style={nameSize(repo.name.split("/").pop()!, 19)} title={repo.name}>
            {breakable(repo.name.split("/").pop()!)}
          </strong>
          <div className="rewind-tally">
            <Digits value={num(repo.count)} />
            <p>{repo.count === 1 ? "run" : "runs"} finished here{repo.count > (otherRepos[0]?.count ?? 0) && otherRepos.length > 0 && ", more than anywhere else"}.</p>
          </div>
          {otherRepos.length === 0 && (
            <svg className="rewind-rook" viewBox="0 0 200 190" aria-hidden="true">
              <path d="M30 0H66V22H82V0H118V22H134V0H170V62L148 80V150H176V190H24V150H52V80L30 62Z" fill="#7d8aff" />
              <path d="M84 190V128A16 16 0 0 1 116 128V190Z" fill="#2438ff" />
            </svg>
          )}
          {otherRepos.length > 0 && (
            <ol className="rewind-bands" start={2}>
              {otherRepos.map((o, i) => (
                <li key={o.name} style={{ flexGrow: o.count, animationDelay: `${i * 80}ms` }}>
                  <span title={o.name}>
                    {o.name.split("/").pop()}
                    <small>{o.name.split("/").slice(0, -1).join("/")}</small>
                  </span>
                  <b>{num(o.count)}</b>
                </li>
              ))}
            </ol>
          )}
        </>
      ),
    },
    suspect && {
      key: "files",
      body: (
        <>
          <h2>The usual suspect</h2>
          <Suspect />
          <div className="rewind-placard" title={suspect.name}>
            <strong style={nameSize(suspect.file, 11)}>{breakable(suspect.file)}</strong>
            <span>
              {plural(suspect.count, "finding")}
              {suspect.repo && ` in ${suspect.repo.split("/").pop()}`}
            </span>
          </div>
          {otherFiles.length > 0 && (
            <>
              <h3>Also in the line-up</h3>
              <ol className="rewind-lineup" start={2}>
                {otherFiles.map((f) => (
                  <li key={f.name} title={f.name}>
                    <b>{f.file}</b>
                    <span>{f.repo.split("/").pop()}</span>
                    <b>{num(f.count)}</b>
                  </li>
                ))}
              </ol>
            </>
          )}
        </>
      ),
    },
    r.busiest_day !== null &&
      r.peak_hour !== null && {
        key: "rhythm",
        body: (
          <>
            <h2>Your rhythm</h2>
            <Dial hours={r.hours} peak={r.peak_hour} />
            <strong className="rewind-persona">{persona(r.peak_hour)}</strong>
            <p>Most runs finished around {String(r.peak_hour).padStart(2, "0")}:00.</p>
            <dl className="rewind-facts">
              <div>
                <dt>Biggest day</dt>
                <dd>{day(r.busiest_day.date)}</dd>
                <dd>{plural(r.busiest_day.count, "run")}</dd>
              </div>
              <div>
                <dt>Longest streak</dt>
                <dd>{plural(r.longest_streak, "day")}</dd>
                <dd className="rewind-chain" aria-hidden="true">
                  {Array.from({ length: Math.min(r.longest_streak, 28) }, (_, i) => (
                    <i key={i} />
                  ))}
                </dd>
              </div>
            </dl>
          </>
        ),
      },
    r.measured_runs > 0 && {
      key: "engine",
      body: (
        <>
          <h2>Under the hood</h2>
          <Digits className="rewind-number" value={short(r.tokens)} layers={[[34, "#5dffb0"], [6, "#04241b"]]} />
          <p>
            tokens, measured in {num(r.measured_runs)} of {plural(r.runs, "run")}. {duration(r.run_seconds)} of
            completed run time.
          </p>
          {r.top_models.length > 0 && (
            <>
              <div className="rewind-tokens" aria-hidden="true">
                {tokenGrid(r.top_models).map((m, i) => (
                  <i key={i} style={{ background: MODEL_COLORS[m], animationDelay: `${(i % 20) * 18}ms` }} />
                ))}
              </div>
              <h3>Completed runs with a recorded model</h3>
              <ol className="rewind-models">
                {r.top_models.map((m, i) => (
                  <li key={m.name}>
                    <i style={{ background: MODEL_COLORS[i] }} />
                    <span title={m.name}>{m.name}</span>
                    <b>{num(m.count)}</b>
                  </li>
                ))}
              </ol>
            </>
          )}
        </>
      ),
    },
    {
      key: "summary",
      body: (
        <>
          <Poster recap={r} ref={poster} />
          <p>Safe to share: totals only, no repository or file names.</p>
        </>
      ),
    },
  ];
  return slides.filter(Boolean) as Slide[];
}

export default function Rewind({ load }: { load: (path: string) => Promise<any> }) {
  const [year, setYear] = useState(() => new Date().getFullYear()),
    [recap, setRecap] = useState<Recap | null>(null),
    [error, setError] = useState(""),
    [index, setIndex] = useState(0);
  const poster = useRef<SVGSVGElement>(null);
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

  const slides = recap && recap.runs > 0 ? slidesFor(recap, poster) : [];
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
          <div aria-live="polite">
            <article key={slide.key} className={`rewind-card rewind-${slide.key}`}>
              {slide.body}
            </article>
          </div>
          <div className="rewind-controls">
            <button className="btn secondary" onClick={() => move(-1)} disabled={at === 0}>
              Back
            </button>
            {at === slides.length - 1 ? (
              <button className="btn primary" onClick={() => poster.current && savePng(poster.current, recap.year)}>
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
