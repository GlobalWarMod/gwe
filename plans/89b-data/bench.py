"""Reproduce the 89b audit with an existing GWE release. See the parent plan."""

import argparse, os, subprocess as sp, hashlib, time, json, re, tempfile, shutil, collections, struct, math, csv, psutil
from pathlib import Path
here = Path(__file__).resolve().parent
folders = ('configs', 'fonts', 'textures', 'levels', 'spawns', 'ai', 'anims', 'sounds', 'scripts')


def sha(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()


def savecopy(p):
    dst = base / p.name
    shutil.copyfile(p, dst)
    assert sha(p) == sha(dst)
    print(dst.name, sha(dst))
    return dst


def other():
    return [(p.pid, p.info['name']) for p in psutil.process_iter(['name']) if str(p.info['name']).lower() in {'gwe.exe', 'rustc.exe', 'cargo.exe', 'link.exe', 'cl.exe'}]


def out(key, s):
    (base / (key + '.txt')).write_text(s, encoding='utf-8')


def read(key):
    return (base / (key + '.txt')).read_text(encoding='utf-8')


def env94(d):
    e = {k: v for k, v in os.environ.items() if not k.startswith(('GWE_', 'RAYON_'))}
    e.update(TEMP=str(d), TMP=str(d), GWE_ROOT=str(d), GWE_TEST_ROOT=str(d), RUST_LOG='warn,gwe=info', RAYON_NUM_THREADS='4', RUST_BACKTRACE='0')
    return e


def rust(name, src, libnames, opts=()):
    """Only build the standalone probe against existing release libraries."""
    v = Path('C:/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe')
    linker = sp.check_output([v, '-latest', '-products', '*', '-find', 'VC/Tools/MSVC/*/bin/Hostx64/x64/link.exe'], encoding='utf-8').splitlines()[0]
    p = base / (name + '.rs')
    p.write_text(src, encoding='utf-8')
    cmd = ['rustc', '--edition=2021', '-C', 'linker=' + linker, '-C', 'opt-level=2', '-L', 'dependency=' + str(deps)]
    for lib in (Path.home() / '.cargo/registry/src').glob('*/windows_x86_64_msvc-*/lib/windows.*.lib'):
        cmd += ['-L', 'native=' + str(lib.parent)]
    for lib in (mt / 'build').glob('mlua-sys-*/out/lib/lua51.lib'):
        cmd += ['-L', 'native=' + str(lib.parent)]
    for k in libnames.split():
        lib = max(deps.glob('lib' + k + '-*.rlib'), key=lambda p: p.stat().st_mtime) if not '@' in k else deps / ('lib' + k.replace('@', '-') + '.rlib')
        k = k.split('@')[0]
        print(lib.name, sha(lib))
        cmd += ['--extern', k + '=' + str(lib)]
    r = sp.run([*cmd, *opts, p, '-o', base / (name + '.exe')], env=env94(base), capture_output=True, timeout=60)
    if r.returncode:
        print(r.stderr.decode('utf-8', 'replace')[-2400:])
    return r.returncode == 0


def runexe(name, key, args=(), dir=None, sec=70):
    d = dir or base
    t = time.perf_counter()
    bg = set(other())
    with (base / (key + '.raw')).open('wb') as log:
        p = sp.Popen([base / (name + '.exe'), *map(str, args)], cwd=d, env=env94(d), stdout=log, stderr=log, creationflags=sp.CREATE_NO_WINDOW)
        proc = psutil.Process(p.pid)
        peak = 0
        limit = False
        while p.poll() is None:
            try:
                peak = max(peak, proc.memory_info().peak_wset)
            except psutil.Error:
                pass
            if time.perf_counter() - t > sec:
                p.kill()
                p.wait()
                limit = True
                break
            time.sleep(0.015)
    s = (base / (key + '.raw')).read_text(encoding='utf-8', errors='replace')
    out(key, s)
    out(key + '.stat', json.dumps([p.returncode, round(time.perf_counter() - t, 3), round(peak / 2 ** 20, 2), limit, len(bg)]))
    print(key, read(key + '.stat'), flush=True)
    return s


def unpack(buf):
    i = 0
    while i < len(buf):
        tag, n = struct.unpack_from('<II', buf, i)
        i += 8
        assert n <= len(buf) - i
        yield (tag, buf[i:i + n])
        i += n


def pack(it):
    return b''.join((struct.pack('<II', k, len(v)) + v for k, v in it))


def subpart(part, t):
    """Subdivide a stock ST part. Preserve indexed seams and the four largest weights."""
    d = dict(unpack(part))
    mode, n = struct.unpack_from('<II', d[3])
    assert mode in [2, 3] and d[1][1] == 5
    vv = []
    for data in struct.iter_unpack('<' + str(mode) + 'H' + str(13 + mode) + 'f', d[3][8:]):
        bones = data[:mode]
        x = data[mode:]
        w = [1 - x[12], x[12]] if mode == 2 else [x[12], x[13], max(0.0, 1 - x[12] - x[13])]
        vv.append((x[:12] + x[-2:], list(zip(bones, w))))
    assert len(vv) == n
    ids = {}
    vb = bytearray()
    ib = []

    def child():
        v = struct.pack('<II', 4, len(ids)) + vb
        i = struct.pack('<I', len(ib)) + struct.pack('<' + str(len(ib)) + 'H', *ib)
        return pack([(1, d[1]), (2, d[2]), (3, v), (4, i)])

    def pt(corners, a, b):
        k = tuple(sorted(((v, j) for v, j in zip(corners, (t - a - b, a, b)) if j)))
        if k in ids:
            return ids[k]
        u = [0.0] * 14
        bw = collections.defaultdict(float)
        for v, j in k:
            z = j / t
            for h, f in enumerate(vv[v][0]):
                u[h] += f * z
            for bone, r in vv[v][1]:
                bw[bone] += z * r
        weights = sorted(bw.items(), key=lambda e: (-e[1], e[0]))[:4]
        weights += [(0, 0.0)] * (4 - len(weights))
        norm = sum((e[1] for e in weights))
        assert norm > 0
        vb.extend(struct.pack('<4H17f', *[e[0] for e in weights], *u[:12], *[e[1] / norm for e in weights[:3]], *u[-2:]))
        ids[k] = len(ids)
        return ids[k]
    for face in struct.iter_unpack('<HHH', d[4][4:]):
        if len(ids) + (t + 1) * (t + 2) // 2 > 65000:
            yield child()
            ids.clear()
            vb.clear()
            ib.clear()
        for a in range(t):
            for b in range(t - a):
                x = pt(face, a + 1, b)
                y = pt(face, a, b + 1)
                ib.extend((pt(face, a, b), x, y))
                if a + b + 1 < t:
                    ib.extend((x, pt(face, a + 1, b + 1), y))
    if ib:
        yield child()


def model(t):
    p = base / f'factor{t}.ogf'
    if p.exists():
        return p
    original_bytes = original.read_bytes()
    assert hashlib.sha256(original_bytes).hexdigest() == '08f4d1d499120c32727df27732510f17102e6d188d4743a01e52836a8060d7fc'
    d = dict(unpack(original_bytes))
    if t != 1:
        d[9] = pack(enumerate((x for i, part in unpack(d[9]) for x in subpart(part, t))))
    counts = [tuple((struct.unpack_from('<I', dict(unpack(part))[k], off)[0] for k, off in [(3, 4), (4, 0)])) for i, part in unpack(d[9])]
    assert sum((v[1] for v in counts)) == 15192 * t * t
    p.write_bytes(pack(d.items()))
    print('GEOM', t, counts, sha(p))
    return p


def prep():
    gd = game / 'gamedata'
    assert not game.exists()
    (gd / hero).parent.mkdir(parents=True)
    (game / 'appdata').mkdir()
    shutil.copyfile(src / 'fsgame.ltx', game / 'fsgame.ltx')
    omf = Path('meshes/actors/stalker_animation.omf')
    shutil.copyfile(src / 'gamedata' / omf, gd / omf)
    for folder in folders:
        sp.run(['powershell.exe', '-NoProfile', '-NonInteractive', '-Command', 'New-Item -ItemType Junction -Path $env:GWE_LINK -Target $env:GWE_DATA -ErrorAction Stop | Out-Null'], check=True, env=dict(os.environ, GWE_LINK=str(gd / folder), GWE_DATA=str(src / 'gamedata' / folder)))
    savecopy(mt / 'gwe.exe')
    print('omf', sha(gd / omf))


# All mesh writes stay under the private game directory. The linked trees are read-only inputs.
def level(tag, t, n, c, w=1920, otherargs='', f=210, level='factory', shot=False, path_override=None, tri_override=None):
    dst = game / 'gamedata' / hero
    assert dst.resolve().is_relative_to(base.resolve()) and dst.resolve() != original.resolve()
    shutil.copyfile(path_override or model(t), dst)
    args = ['--root', game, '--headless', '--frames', f, '--resolution', f'{w}x{w * 9 // 16}',
            '--no-sync-shaders', '--shader-cache', 'off', '--no-portal-cull', '--no-audio', '--no-vsync',
            '--autosave', 'off', '--npcs', n, '--profile', 'metrics',
            '--metrics-out', base / (tag + '.json'), '--level', level, '--fixed-time', 1,
            '--details', 'off', '--view-far', 600, '--cull-stats', '--play']
    if c:
        args += ['--shadows', '--shadow-cascades', c, '--shadow-res', 1024, '--shadow-pcf', 1]
    if shot:
        args += ['--screenshot', base / (tag + '.png')]
    args += otherargs.split()
    s = runexe('gwe', tag, args, game, sec=150)
    out(tag + '.params', json.dumps([t, n, c, w, otherargs, f, level, shot]))
    if 'level.geom:' not in s or 'frames: ' + str(f) + ' ' not in s or (n > 0 and str(tri_override or 5064 * t * t) + ' triangles' not in s):
        print(s[:290], s[-470:])
        raise ValueError(tag)
    return s


def suite_game():
    for rep in [0, 1]:
        cases = [(1, 0, 4), (1, 100, 4), (2, 100, 4), (3, 100, 4), (4, 100, 4), (5, 100, 4), (6, 100, 4), (3, 100, 0), (6, 100, 0), (5, 200, 4), (6, 200, 4)]
        for t, n, c in cases if not rep else cases[::-1]:
            tag = f'f{t}n{n}c{c}r{rep}'
            s = level(tag, t, n, c, f=240)
            print(next((l for l in s.splitlines() if l.startswith('frames:')))[-40:])


def more_game():
    cases = [(6, 150, 4, 1920), (6, 170, 4, 1920), (6, 200, 2, 1920), (4, 200, 4, 1920), (4, 100, 4, 2560), (4, 100, 4, 3840), (6, 100, 4, 2560), (6, 100, 4, 3840)]
    for rep in [0, 1]:
        for t, n, c, w in cases if not rep else cases[::-1]:
            tag = f'g{t}n{n}c{c}w{w}r{rep}'
            s = level(tag, t, n, c, w=w, f=360)
            print(next((l for l in s.splitlines() if l.startswith('frames:')))[-40:])


def extra_game():
    """Mix the first part at factor 4 with the second at factor 6, then try the real asset."""
    d = dict(unpack(original.read_bytes()))
    a, b = [list(unpack(dict(unpack(model(t).read_bytes()))[9])) for t in (4, 6)]
    d[9] = pack([(0, a[0][1]), (1, b[-1][1])])
    (base / 'mix.ogf').write_bytes(pack(d.items()))
    asset = src / 'gamedata/meshes/actors/stalker_kontrol/actor_perimetr_1_opscore.ogf'
    print('asset', sha(asset))
    pairs = [(7, 100, 4), (8, 100, 4), (7, 200, 4), (7, 300, 4), (7, 100, 2), (7, 100, 0)]
    for rep in range(2):
        for t, n, c in pairs if not rep else pairs[::-1]:
            tag = f'h{t}n{n}c{c}r{rep}'
            s = level(tag, t, n, c, f=360, path_override=asset if t == 8 else base / 'mix.ogf', tri_override=57477 if t == 8 else 100064)
            print(next((l for l in s.splitlines() if l.startswith('frames:')))[-40:])


def grid(tag, width, views, mode, lines):
    codes = [','.join(map(str, row)) for row in lines]
    raw = runexe('poly', tag, [width, views, mode, *codes], sec=235)
    assert json.loads(read(tag + '.stat'))[0] == 0, raw[-500:]
    assert 'TIMERS true' in raw and raw.count('POLY ') == len(lines), raw[-400:]


def skin(q, n, c=0, f=120, k='skin'):
    return (k, q, n, c, 1, f)


def bench():
    main = [skin(50, 0)] + [skin(q, 100, c) for q in (36, 71, 112, 158, 224) for c in (0, 4)]
    main += [skin(112, 100, 2), skin(158, 100, 2)]
    main += [skin(158, n, 4) for n in (150, 250, 300, 350, 400)]
    main += [skin(158, n, 0) for n in (500, 800, 1000, 1200, 1400)]
    for j in range(3):
        seq = main if j == 0 else main[::-1] if j == 1 else main[::2] + main[1::2]
        grid('main' + str(j), 1920, 'one', 'fwd', seq)


def more():
    A = [skin(50, 100, 0, 120, t) for t in ('skin', 'split', 'separate')] + [skin(50, 100, 4, 120, t) for t in ('skin', 'split', 'separate')]
    A += [skin(112, 100, 4, 120, t) for t in ('skin', 'split', 'separate')] + [skin(36, 1000, 0, 120, t) for t in ('skin', 'separate')]
    A += [('world', 50, 100, 0, n, 120) for n in (1, 100, 1000, 4000)] + [('world', 112, 100, c, 1, 120) for c in (0, 4)] + [('world', 50, 100, 4, n, 120) for n in (1, 1000)]
    B = [skin(q, 100, c) for q in (36, 112, 158) for c in (0, 4)]
    for j in range(2):
        grid('alt' + str(j), 1920, 'one', 'fwd', A if j == 0 else A[::-1])
        for key, w, view, mode in [('many', 1920, 'three', 'fwd'), ('qhd', 2560, 'one', 'fwd'), ('uhd', 3840, 'one', 'fwd'), ('def', 1920, 'one', 'def')]:
            grid(key + str(j), w, view, mode, B if j == 0 else B[::-1])
    grid('pipe', 1920, 'one', 'pipe', B + [skin(158, k, 4) for k in (200, 300, 400)])


def scan():
    paths = sorted(meshes.rglob('*.ogf'))
    r = sp.run([base / 'inventory.exe'], input=''.join((str(p) + '\n' for p in paths)), cwd=base, env=env94(base), capture_output=True, encoding='utf-8', timeout=170)
    assert r.returncode == 0 and len(r.stdout.splitlines()) == len(paths), r.stderr[-460:]
    out('inventory', '\n'.join((str(p.relative_to(meshes)).replace(chr(92), '/') + '\t' + l for p, l in zip(paths, r.stdout.splitlines()))))
    print('files', len(paths), r.stderr)


def inv():
    grouped = collections.defaultdict(list)
    counts = collections.Counter()
    for l in read('inventory').splitlines():
        path, data = l.split('\t')
        if data in ('err', 'other'):
            counts[data] += 1
            continue
        r = [*map(int, data.split()), path]
        grouped['all'].append(r)
        grouped[path.split('/')[0]].append(r)
    print(counts)
    for key, r in grouped.items():
        t = sorted((x[0] for x in r))
        print(key, len(r), *[t[math.ceil(q * len(t)) - 1] for q in [0.5, 0.95, 0.99, 1.0]], 'ge20/50/100', *[sum((y >= i for y in t)) for i in [20000, 50000, 100000]], 'pm', sum((x[3] != 0 for x in r)))
        if key in ['actors', 'monsters', 'dynamics', 'globalwar_weapons']:
            print(max(r))
    print([r for r in grouped['all'] if r[-1].endswith('stalker_hero/stalker_hero_1.ogf')])
    for pattern in ['_world.ogf', '_hud.ogf', 'dynamics/weapons/']:
        rows = sorted((x[0] for x in grouped['all'] if pattern in x[-1]))
        print(pattern, len(rows), *[rows[math.ceil(q * len(rows)) - 1] for q in [0.5, 0.95, 0.99, 1.0]], sum((t >= 50000 for t in rows)))
    print('PM', max((x for x in grouped['all'] if x[3] > 0), key=lambda x: x[4], default=None))
tags = [k + str(j) for k in ('main', 'alt', 'many', 'qhd', 'uhd', 'def') for j in range(3 if k == 'main' else 2)] + ['pipe']


def srows():
    for tag in tags:
        for line in read(tag).splitlines():
            if line.startswith('POLY '):
                _, width, spec, *rr = line.split()
                yield [tag, width, *spec.split(','), *rr]


def sim_game(tag, t, k, f=360):
    s = level(tag, t, 0, 4, f=f, path_override=base / 'mix.ogf' if t == 7 else None, otherargs=f'--sim --sim-agents 4096 --sim-distance 600 --sim-render {k} --combat')
    return s


def sim_full():
    """Exercise the same meshes in the combat simulation with a cap on rendered actors."""
    cases = [(1, 100), (7, 100), (7, 200), (7, 250), (7, 300), (1, 300)]
    for rep in [0, 1]:
        for t, k in cases if not rep else cases[::-1]:
            tag = f'sim{t}n{k}r{rep}'
            s = sim_game(tag, t, k)
            assert f'skinned: {k} instances' in s and f'rendered {k}.0 avg' in s
            print(next((l for l in s.splitlines() if l.startswith('frames:')))[-40:])


def sim_extra():
    for rep, order in [(0, [350, 400, 250]), (1, [250, 400, 350])]:
        for k in order:
            tag = f"sim7n{k}r{rep + (2 if k == 250 else 0)}"
            s = sim_game(tag, 7, k)
            assert f"skinned: {k} instances" in s and f"rendered {k}.0 avg" in s
            print(next(line for line in s.splitlines() if line.startswith("frames:"))[-40:])


def game_rows():
    for f in sorted(base.glob('*.params.txt')):
        tag = f.name.split('.')[0]
        t, n, c, w, extra, frames, scene, shot = json.loads(read(tag + '.params'))
        if shot or tag == 'simtest':
            continue
        sim = tag.startswith('sim')
        if sim:
            n = int(extra.split('--sim-render ')[1].split()[0])
        log = read(tag)

        def get(pat):
            m = re.search(pat, log, re.MULTILINE)
            assert m, (tag, pat)
            return m.groups()
        cpu, encode, submit, draws, wall, fps = get('^frames: ' + str(frames) + ' \\| avg frame CPU ([\\d.]+) ms .*?chain\\) ([\\d.]+) ms .*?submit ([\\d.]+) ms .*?calls ([\\d.]+) \\| wall ([\\d.]+) ms \\(([\\d.]+) FPS')
        n_geo, bones, verts, tris = get('^skinned: (\\d+) instances \\| (\\d+) bones \\| (\\d+) vertices .*?\\((\\d+) triangles\\)') if n else (0, 0, 0, 0)
        assert int(n_geo) == n
        assert n == 0 or int(tris) == {7: 100064, 8: 57477}.get(t, 5064 * t * t)
        sh_n, sh_calls, sh_tris = get('extra shadow passes (\\d+) / draw calls (\\d+) / triangles (\\d+) per frame')
        assert int(sh_n) == c
        static, = get('^world: .*? (\\d+) triangles \\|')
        frac, = get('^cull Primary +(?:portal off|frustum [+] far) .*?drawn ([\\d.]+)%')
        marks, = get('^gpu marks: frames expected \\d+ \\| harvested (\\d+)')
        tick = [''] * 4
        if sim:
            assert f'rendered {n}.0 avg' in log
            tick = get('360 ticks @ 60 Hz \\| tick avg ([\\d.]+) ms p95 ([\\d.]+) ms p99 ([\\d.]+) ms max ([\\d.]+) ms')
        prep, = get('avg CPU prep ([\\d.]+) ms/frame') if n else (0,)
        assert f'view Primary   target {w}x{w * 9 // 16}' in log
        status, duration, rss, timeout, bg = json.loads(read(tag + '.stat'))
        assert status == 0 and (not timeout)
        gpu = []
        for name in ('Scene', 'Shadow'):
            if name == 'Shadow' and not c:
                gpu.extend(['', ''])
                continue
            gpu.extend(get(r'^gpu pass Primary +/ ' + name + r' +\d+ samples \| avg ([\d.]+) ms \| p95 ([\d.]+) ms'))
        yield [tag, w, frames, n, bones, verts, tris, int(tris) * n, static, frac, c, sh_calls, sh_tris, draws, cpu, encode, submit, prep, marks, wall, round(float(wall) / frames, 4), fps, rss, bg, *tick, *gpu]
game_head = 'run,width,frames,instances,bones,vertices_per_mesh,triangles_per_mesh,actor_triangles_per_view,static_total_triangles,static_drawn_pct,cascades,shadow_calls,shadow_triangles,avg_draws,avg_cpu_frame_ms,avg_cpu_encode_ms,avg_cpu_submit_ms,avg_cpu_npc_prep_ms,gpu_harvested,wall_loop_ms,avg_wall_ms,fps,peak_wset_mib,background_count,tick_mean_ms,tick_p95_ms,tick_p99_ms,tick_max_ms,scene_sample_avg_ms,scene_sample_p95_ms,shadow_sample_avg_ms,shadow_sample_p95_ms'
synthetic_head = 'run,width,kind,q,instances,cascades,parts,frames,triangles_primary,vertices_x_instances,pixels_changed,view_entries_p50,draws_p50,shadow_triangles_p50,shadow_triangles_p95,avg_drained_ms,loop_p95_ms,encode_p50_ms,gpu_p50_ms,gpu_p95_ms,gpu_p99_ms,gpu_positive,harvested,lost,missing,loop_p50_ms,submit_p50_ms'


def export_csv(name, head, rows):
    with (base / (name + '.csv')).open('w', encoding='utf-8', newline='') as fp:
        w = csv.writer(fp, lineterminator='\n')
        w.writerow(head.split(','))
        for r in rows:
            assert len(r) == len(head.split(','))
            w.writerow(r)


def unlink_junctions():
    """Remove only our junctions. Keep logs, EXEs and copies in the temp directory."""
    gd = game / 'gamedata'
    if not gd.is_dir():
        return
    assert gd.resolve().is_relative_to(base.resolve())
    for folder in folders:
        p = gd / folder
        if p.is_junction() and p.resolve() == (src / 'gamedata' / folder).resolve():
            p.rmdir()
if __name__ == '__main__':
    parser = argparse.ArgumentParser(description='GWE 89b. Windows, Python 3.12+, psutil. No engine build.')
    parser.add_argument('suite', choices=['game', 'inventory', 'renderer', 'all'])
    parser.add_argument('--root', type=Path, default=Path('D:/Games/GlobalWarRust'))
    parser.add_argument('--release', type=Path, default=Path('D:/Games/gwe-targets/mt-session-20261227/release'))
    args = parser.parse_args()
    if not __debug__:
        raise SystemExit('Run without -O')
    src = args.root.resolve()
    mt = args.release.resolve()
    deps = mt / 'deps'
    base = Path(tempfile.mkdtemp(prefix='gwe_poly_')).resolve()
    print('Output', base, flush=True)
    game = base / 'game'
    hero = Path('meshes/actors/stalker_hero/stalker_hero_1.ogf')
    original = src / 'gamedata' / hero
    meshes = src / 'gamedata/meshes'
    if args.suite in ('renderer', 'all'):
        assert rust('poly', (here / 'renderer.rs').read_text(encoding='utf-8'), 'gwe_render@ae33b8d71cb0ec8c gwe_rhi@2b8c208c5bff93d6 gwe_rhi_wgpu@4f2512cc2e30068b glam@b48b295440741ab7 gwe_profiler@1377e0c5e11304ce')
        bench()
        more()
        export_csv('renderer', synthetic_head, srows())
    if args.suite in ('inventory', 'all'):
        assert rust('inventory', (here / 'inventory.rs').read_text(encoding='utf-8'), 'gwe_assets_xray@234188e72a9f22ba')
        scan()
        inv()
    if args.suite in ('game', 'all'):
        try:
            prep()
            for i in range(1, 7):
                model(i)
            level('pilot', 3, 100, 4, f=90, shot=True)
            suite_game()
            more_game()
            extra_game()
            sim_full()
            sim_extra()
            export_csv('factory', game_head, game_rows())
        finally:
            unlink_junctions()
