<div align="center">

<img src="assets/logo.jpg" alt="AnyaWave logo" width="120" />

# AnyaWave

**Lavalink-compatible audio server written in Rust**

<img src="assets/banner.gif" alt="AnyaWave: Spotify, YouTube, Apple Music, SoundCloud and Discord" width="600" />

<br />

![Rust](https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white)
![Lavalink v4](https://img.shields.io/badge/Lavalink-v4%20API-7c3aed?style=for-the-badge)
![Docker](https://img.shields.io/badge/Docker-ready-2496ED?style=for-the-badge&logo=docker&logoColor=white)
![Render](https://img.shields.io/badge/Render-friendly-46E3B7?style=for-the-badge&logo=render&logoColor=white)

**[🇹🇭 ไทย](#-ไทย) · [🇬🇧 English](#-english) · [🇪🇸 Español](#-español)**

</div>

---

<a id="-ไทย"></a>
## 🇹🇭 ไทย

### AnyaWave คืออะไร

AnyaWave คือเซิร์ฟเวอร์เสียงที่เข้ากันได้กับ **Lavalink v4** เขียนด้วย **Rust** ใช้เป็นตัวส่งเพลงให้บอทดิสคอร์ด (Lavalink client เดิมที่คุณใช้อยู่ต่อได้เลย) เบาและเร็ว เหมาะกับโฮสต์ราคาประหยัดอย่าง Render

### ใหม่ใน v.1.3

- 🆕 **AnyaWave API v.1.3** (preview, อยู่ที่ `/v5`) ใช้คู่กับ v4 ได้ มีคิวเพลง, undo, sleep timer, snapshot และ WebSocket ที่รับอีเวนต์และส่งคำสั่งได้ ดู [docs/api-v5.md](docs/api-v5.md)
- 🔌 **ปลั๊กอินภายนอก** เขียนด้วยภาษาอะไรก็ได้ ดู [docs/plugin-protocol.md](docs/plugin-protocol.md)
- 🎵 แหล่งเพลงเพิ่ม: Deezer, Tidal, Audius, Bandcamp, QQ Music, JOOX, Amazon Music, วิทยุ และ Mixcloud
- 📝 **ล็อกอ่านง่าย 3 ภาษา** (ไทย อังกฤษ สเปน) ตั้ง `AW_LOG_LANG=th` หนึ่งเหตุการณ์ต่อหนึ่งบรรทัด และยังมีล็อกแบบละเอียดไว้ไล่ปัญหา ดู [LOGGING.md](LOGGING.md)

### ความสามารถ

- 🔌 **Lavalink v4 API (4.2.0)** ทั้ง REST และ WebSocket รองรับ voice แบบ DAVE
- 🎚️ **ฟิลเตอร์เสียง** volume, equalizer, karaoke, timescale, tremolo, vibrato, distortion, rotation, channelMix, lowPass, preamp, parametricEq, stereo, echo, reverb, compressor, limiter, preset
- 🔀 **Crossfade และ Gapless** เป็นส่วนเสริมของ AnyaWave (ส่งผ่าน `crossfade` และ `nextTrack` ตอนอัปเดต player)
- 🎧 **Hi-fi stream** ส่งเสียงคุณภาพสูงผ่าน HTTP (`/hifi/stream`) ได้หลายระดับ (`efficient`, `high`, `lossless`, `hires`, `studio`) เป็น FLAC / ALAC / WAV สูงสุด 32-bit / 768 kHz ถ้าไฟล์ต้นทางมี ต้องมี ffmpeg
- 🧩 **ระบบปลั๊กอิน** แหล่งเพลงเป็นไฟล์เดียวต่อหนึ่งปลั๊กอิน เพิ่มใหม่ได้ง่าย
  - **SoundCloud** เปิดเสมอ: เสียงและข้อมูลเพลง (ลิงก์, เพลย์ลิสต์, `scsearch:`)
  - **YouTube / YouTube Music / Spotify / Apple Music** เป็นแบบ metadata เท่านั้น แล้วระบบจะหาเพลงที่ตรงที่สุดบน SoundCloud มาเล่นแทน
- 🛡️ **ความปลอดภัย** รหัสผ่านสองโหมด, ล็อกเมื่อใส่รหัสผิดบ่อย (ตอบ 429), ไม่พิมพ์ความลับลงล็อก
- 📋 **ล็อกตอนสตาร์ตอ่านง่าย** บอกเฉพาะที่ต้องรู้ และบอกวิธีแก้ทุกบรรทัดที่ผิด (`AW_LOG_FORMAT=full` แสดงครบทุกการตั้งค่า)
- ♻️ **ปิดเครื่องอย่างนุ่มนวล** รับ SIGTERM แล้วปิดการเชื่อมต่อเสียงก่อน (เหมาะกับการ deploy บน Render)

### ตั้งรหัสผ่าน (จำเป็น)

**ต้องตั้งอย่างใดอย่างหนึ่ง ไม่งั้นเซิร์ฟเวอร์จะสตาร์ตไม่ขึ้น** ไม่มีรหัสดีฟอลต์และไม่มีการสุ่มรหัสให้

| โหมด | ตัวแปร | เหมาะกับ | หมายเหตุ |
|---|---|---|---|
| 1. ข้อความธรรมดา | `AW_PASSWORD` | เริ่มต้นเร็ว | ใช้แบบเดียวกับ `password:` ของ Lavalink ปฏิเสธค่าว่าง, ช่องว่างล้วน และ `youshallnotpass` |
| 2. Argon2id hash | `AW_PASSWORD_HASH` | ปลอดภัยกว่า | เซิร์ฟเวอร์เก็บแค่ hash ไม่เก็บรหัสจริง |

- ถ้าตั้งทั้งสองตัว จะใช้ `AW_PASSWORD_HASH` และเมิน `AW_PASSWORD` (มีคำเตือนในล็อก)
- `AW_PEPPER` (ไม่บังคับ, ใช้กับโหมด 2 เท่านั้น) ยาวอย่างน้อย 16 ตัวอักษร ต้องใช้ค่าเดียวกับตอนสร้าง hash ถ้าเปลี่ยนภายหลังทุกการล็อกอินจะล้มเหลวและต้องสร้าง hash ใหม่
- hash ที่ไม่ใช่ `argon2id` หรืออ่อนเกินไป (memory < 19 MiB หรือ iterations < 2) จะถูกปฏิเสธ
- แนะนำรหัสผ่านสุ่มยาว 20 ตัวอักษรขึ้นไป

**สร้าง hash (โหมด 2):**

```bash
printf '%s' 'รหัสผ่านยาวๆ-ของคุณ-อย่างน้อย-20-ตัว' | aw-server --make-hash
# ถ้าใช้ pepper:
printf '%s' '...' | AW_PEPPER='ค่าสุ่มอย่างน้อย16ตัว' aw-server --make-hash
```

นำบรรทัด `$argon2id$...` ที่ได้ไปใส่ใน `AW_PASSWORD_HASH` (ใน shell ให้ครอบด้วย single quote เพราะมี `$`)

**ไม่มี shell (เช่นใช้มือถือ + Render):** ตั้ง `AW_SETUP_PASSWORD` (และ `AW_PEPPER` ถ้าใช้) แล้ว deploy ก็จะได้ hash ในล็อก จากนั้นคัดลอกไปใส่ `AW_PASSWORD_HASH`, **ลบ `AW_SETUP_PASSWORD` ทิ้ง** แล้ว deploy ใหม่ (ในโหมดนี้เซิร์ฟเวอร์จะไม่สตาร์ต)

### ติดตั้ง

**1) ดึงโค้ดด้วย Git**

```bash
git clone https://github.com/AnyaWave-Team/anyawave-native.git
cd anyawave-native
```

**2) เลือกวิธีรัน**

**แบบ Docker (แนะนำ)**

```bash
docker build -t anyawave .
docker run -p 10000:10000 -e AW_PASSWORD='รหัสผ่านของคุณ' anyawave
```

**แบบ Cargo (build เอง)**

ต้องมี Rust, `build-essential`, `cmake`, `pkg-config`, `libopus-dev`, `clang` และ `ffmpeg` (ถ้าจะใช้ hi-fi)

```bash
cargo build --release -p aw-server
AW_PASSWORD='รหัสผ่านของคุณ' PORT=2333 ./target/release/aw-server
```

**แบบ Render**

1. สร้าง Web Service จากรีโปนี้ (ใช้ `Dockerfile` ที่มีให้)
2. ใส่ Environment Variables: `AW_PASSWORD` หรือ `AW_PASSWORD_HASH`
3. ตั้ง Health Check Path เป็น `/health`
4. แพลนเล็กสุด (0.1 CPU / 512 MB) ที่มีหลายห้อง: เพิ่ม `AW_PACKET_MS=60` แล้วลองฟังกับบอทของคุณก่อน

**เครื่องเล็ก 0.1 CPU รับได้กี่ห้อง** (วัดบนคอร์ AMD EPYC ที่จำกัดไว้ 10% แรม 512 MB ใช้ `AW_PACKET_MS=60`)

| ห้อง | เพลงที่ไม่ซ้ำกันในขณะนั้น | ผล |
|---|---|---|
| 50 | 5 | ลื่น สเตอริโอ 128 kbps |
| 20 | 8 | ลื่น สเตอริโอราว 80 kbps |
| 50 | 15 | ลื่น แต่เสียงเป็นโมโน 64 kbps |
| 20 | 20 | สุดขีดแล้ว: โมโน 64 kbps และมีสะดุดสั้นๆ (0.3-0.6 วินาที) บ้างตอนที่ทุกห้องเริ่มเพลงใหม่พร้อมกัน |
| 50 | 50 (เพลงใหม่ทั้งหมด) | ไม่ไหว กระตุก |

ตัวที่กิน CPU คือจำนวน "เพลงใหม่ที่ต้องแปลงพร้อมกัน" ไม่ใช่จำนวนห้อง ถ้า CPU ไม่พอ คุณภาพจะลดลงเองทีละขั้น (จนถึงโมโน 64 kbps) และกลับมาเองเมื่อว่าง (เพลงที่แปลงตอนเครื่องแน่นจะถูกแปลงใหม่ให้เต็มคุณภาพเมื่อเปิดอีกครั้งตอนว่าง) ห้องที่เปิดฟิลเตอร์ (ยกเว้นลดระดับเสียง) ต้องแปลงแยกของตัวเอง

### ตัวแปร environment

| ตัวแปร | ค่าเริ่มต้น | ความหมาย |
|---|---|---|
| `AW_PASSWORD` | ไม่มี | รหัสผ่านแบบข้อความธรรมดา (โหมด 1) |
| `AW_PASSWORD_HASH` | ไม่มี | hash Argon2id (โหมด 2) |
| `AW_PEPPER` | ไม่ตั้ง | pepper สำหรับ hash (ไม่บังคับ, 16+ ตัวอักษร) |
| `PORT` | `2333` (Docker: `10000`) | พอร์ตที่เซิร์ฟเวอร์ฟัง |
| `AW_LOG_LANG` | ภาษาของระบบ | ภาษาของล็อก: `th`, `en`, `es` |
| `AW_LOG_FORMAT` | `easy` | `easy` = อ่านง่าย, `full` = แบบเทคนิค ดู [LOGGING.md](LOGGING.md) |
| `AW_LIGHT` | ปิด | `on` = โหมดเบา: ใช้ CPU น้อยที่สุดโดยยังส่ง 192 kbps ทำงานบนคอร์เดียวจนกว่าคอร์นั้นจะเกือบเต็ม เพลงที่ถูกเล่นตั้งแต่ครั้งที่สองขึ้นไปไม่ต้องแปลงใหม่ (เก็บไว้ 2 นาที ใช้แรมเพิ่มได้ถึง 32 MB) หาเพลงใหม่ใช้ CPU ราวครึ่งเดียว และไม่ค้นหาทั้งเพลย์ลิสต์ล่วงหน้า ส่งแพ็กเก็ตทีละ 2 ทุก 40 ms (`AW_SEND_MS=20` = ทีละ 1 เหมือนเดิม) และ hi-fi `tier=high` ส่งเพลงต้นทาง MP3 เป็น MP3 ตรงๆ (`audio/mpeg`) และส่ง AAC ในไฟล์ M4A ตามเดิม ไม่แปลงใหม่ ห้องใช้ตัวแปลง Opus ของ AnyaWave เอง (CPU ที่มี AVX2) ซึ่งเหนือ 15.6 kHz เก็บแค่ความดังของเสียง ไม่เก็บรายละเอียด (`AW_COMPLEXITY=0` = ใช้ libopus เก็บครบ แต่ใช้ CPU มากกว่า) ไม่สนใจ `AW_QUALITY` |
| `AW_MAX` | ปิด | `on` = โหมด max: เสียงดีที่สุดเท่าที่ทำได้ แลกกับ CPU แรม และเน็ต ห้องส่ง 510 kbps (Opus complexity 10) ลดเสียงลงเล็กน้อยก่อนถึงจุดที่ดังเกิน เสียงจึงไม่แตกที่ปลายทาง (โหมดอื่นเพลงที่มาสเตอร์ดังจะถูกตัดยอดคลื่น) แปลง 44.1 → 48 kHz ละเอียดขึ้น เล่นต้นฉบับ FLAC/WAV จาก Internet Archive ในห้องด้วยถ้ามีและมาเร็วพอ หาไฟล์ต่อจนกว่าจะเจอไฟล์ที่เสียงแหลมไปถึง 19 kHz (วัดจากเสียงจริง ไม่ดูบิตเรตที่ไฟล์บอก) โหลดเพลงทั้งเพลงไว้ในแรม (ไม่เกิน 96 MB ต่อเพลง) และ hi-fi `tier=high` ส่ง MP3 เป็น MP3 ตรงๆ (`audio/mpeg`) ใช้ CPU ต่อห้องราว 2 เท่าของ `AW_QUALITY=max` ไม่สนใจ `AW_QUALITY` และ `AW_SONG_CACHE_MB` ใช้พร้อม `AW_LIGHT` ไม่ได้ (โหมดเบาชนะ) และไม่ทำงานบนเครื่องที่มีไม่ถึงครึ่งคอร์ |
| `AW_QUALITY` | 192 kbps (เครื่องเล็ก 144) | คุณภาพเสียงที่ส่งเข้า Discord: `eco` = 64, `high` = 320, `max` = 510 kbps (สูงสุดที่ Opus ทำได้ ราว 230 MB ต่อชั่วโมงต่อห้อง) ยิ่งสูงยิ่งใช้เน็ตมาก: 192 ใช้ราว 86 MB ต่อชั่วโมงต่อห้อง, 128 ใช้ 58 MB |
| `AW_BITRATE` | ไม่ตั้ง | กำหนดบิตเรตเอง (bit/s) แทนค่าของ `AW_QUALITY` เช่น `128000` = เท่ารุ่นก่อน |
| `AW_HIFI_MAX` | `2` | จำนวนสตรีม hi-fi พร้อมกันสูงสุด |
| `AW_HIFI_URL_KEY` | ปิด | `on` = ให้ `/hifi/stream` รับรหัสผ่านใน URL (`?key=`) แบบเดิม ไม่แนะนำ เพราะ URL ค้างอยู่ในล็อก ใช้ลิงก์จาก `/hifi/link` แทน ([docs/api.md](docs/api.md)) |
| `AW_MAX_PLAYERS` | `0` (ไม่จำกัด) | จำนวน player สูงสุด |
| `AW_PLUGINS` | `youtube,youtubemusic,spotify,applemusic,deezer,tidal,audius,bandcamp,qqmusic,joox,amazonmusic,radio,mixcloud` | ปลั๊กอินที่โหลด (SoundCloud เปิดเสมอ) |
| `AW_YOUTUBE_MAX_TRACKS` | `200` | จำนวนเพลงสูงสุดต่อ YouTube playlist (ไม่เกิน 1000) |
| `AW_YOUTUBE_LINK_LIST` | `on` | `off` = ลิงก์ `watch?v=..&list=..` ให้แค่วิดีโอเดียว ไม่เปิดทั้ง playlist |
| `AW_SOUND_CHECK` | `on` | เทียบเสียงกับตัวอย่างทางการ 30 วิ เพื่อเลือกไฟล์ที่ตรงต้นฉบับ `off` = ดูแค่ชื่อ, `strict` = ไม่เล่นถ้าเจอแต่เวอร์ชันอื่น |
| `AW_ARCHIVE` | `on` | หาไฟล์แท้ใน Internet Archive (archive.org) ด้วย ทั้งจากชื่อเพลงและชื่ออัลบั้ม ถ้า SoundCloud และ Audius ยังไม่มีไฟล์แท้ `off` = ปิด |
| `AW_FRAME_MS` | `20` | ความยาวแพ็กเก็ตเสียงที่ส่งไป Discord: `20`, `10` หรือ `5` มิลลิวินาที (`10` และ `5` เป็นโหมดทดลอง ใช้เน็ตและ CPU มากขึ้น ดู `application.yml`) |
| `AW_PACKET_MS` | `20` | `60` = รวม 3 แพ็กเก็ตส่งเป็นก้อนเดียว เสียงเหมือนเดิมทุกบิต แต่ส่งน้อยลง 3 เท่า ช่วยเครื่องเล็กที่มีหลายห้อง (ถ้าเน็ตทำหาย 1 ก้อน เสียงหาย 60 ms แทน 20 ms) |
| `AW_CPU_LIMIT` | อ่านจากคอนเทนเนอร์ | จำนวนคอร์ที่ใช้ได้ เช่น `0.1` ต่ำกว่า `0.5` = โหมดเครื่องเล็ก (`0` = ไม่จำกัด) |
| `AW_SONG_CACHE_MB` | เครื่องเล็ก: 1/4 ของแรม ไม่เกิน `128` / โหมดเบา: `32` / เครื่องอื่น: `0` | แรมสำหรับเก็บเพลงที่แปลงแล้ว เพลงเดียวกันแปลงครั้งเดียว ใช้ร่วมกันทุกห้อง (`0` = ปิด ไม่มีการเขียนลงดิสก์) |
| `AW_ONE_CORE` | `1` | เฉพาะเครื่องเล็กและโหมดเบา: ให้ทุกเธรดอยู่คอร์เดียว ใช้ CPU น้อยลง โหมดเบาจะใช้คอร์อื่นเพิ่มเองเมื่อคอร์นั้นเกือบเต็ม (`0` = ปิด) |
| `AW_KEEP_WARM_MIN` | `30` | QQ Music และ JOOX อยู่ไกล เซิร์ฟเวอร์จะเปิดการเชื่อมต่อค้างไว้กี่นาทีหลังลิงก์ล่าสุด (หรือหลังเปิดเซิร์ฟเวอร์) ลิงก์จึงโหลดเร็วขึ้นราว 1 วินาที (`0` = ปิด) |
| `AW_APPLE_COUNTRY` | `us` | storefront ของ Apple Music |

### เชื่อมต่อจากบอท

ตั้ง Lavalink client ของคุณดังนี้

- **Host:** โดเมนหรือ IP ของเซิร์ฟเวอร์
- **Port:** พอร์ตที่ตั้งไว้ (เช่น `443` หลัง HTTPS บน Render)
- **Password:** รหัสผ่านจริงที่คุณตั้ง (ไม่ใช่ hash)
- **Secure:** เปิด (`true`) เมื่อใช้ HTTPS/WSS

> ⚠️ Lavalink client ส่งรหัสผ่านเป็นข้อความธรรมดา จึงควรเชื่อมต่อผ่าน **HTTPS/WSS** เสมอ

### ข้อจำกัดที่ควรรู้

- YouTube Music เปิดลิงก์เพลง อัลบั้ม playlist ศิลปิน (เพลงยอดนิยม) และวิทยุ (`list=RDAMVM...`) ค้นหาด้วย `ytmsearch:` ถ้าลิงก์เป็น MV จะใช้ความยาวของตัวเพลงตอนหาเสียง
- YouTube, YouTube Music และ Spotify อ่านข้อมูลจากหน้าเว็บสาธารณะ (ไม่เป็นทางการ) จึงอาจพังเมื่อเว็บเปลี่ยนหน้าตา และ IP ของโฮสต์อาจถูกบล็อก
- `spsearch:` ของ Spotify ต้องตั้ง `AW_SPOTIFY_CLIENT_ID` และ `AW_SPOTIFY_CLIENT_SECRET` ส่วนเพลย์ลิสต์/อัลบั้มได้ประมาณ 50 เพลงแรก
- ถ้าเจอแต่ไฟล์ที่ถูกทำช้าลงหรือเร่งขึ้น (`slowed`, `sped up`) จะเทียบเสียงที่ความเร็วเดิมของเพลง ถ้าเป็นไฟล์แท้จะปรับความเร็วกลับให้ตอนเล่น
- ถ้าทั้ง SoundCloud และ Audius ไม่มีไฟล์ที่ตรงต้นฉบับ จะเล่นไฟล์ที่เสียงใกล้ที่สุด ถ้าไม่มีก็เล่นไฟล์ที่ชื่อใกล้ที่สุด ซึ่งอาจเป็นคัฟเวอร์หรือเวอร์ชันอื่น (ตั้ง `AW_SOUND_CHECK=strict` เพื่อไม่ให้เล่น) ตัวเล่นจะรอไฟล์แท้ได้ไม่เกิน 8 วินาที (ส่วนใหญ่ราว 2 วินาที) ถ้าไม่ทันจะเล่นตัวที่ดีที่สุดที่เจอไปก่อน แล้วหาต่อเบื้องหลังไว้ใช้ครั้งหน้า (เครื่องเล็กที่มีไม่ถึง 0.5 คอร์ฟังเทียบไม่ทัน ครั้งแรกจึงเลือกจากแหล่งที่มา ชื่อ และความยาวของไฟล์) และถ้า SoundCloud มีแค่พรีวิวจะเล่นได้ 30 วินาที

### Git: ใช้งานพื้นฐาน

```bash
git pull                              # ดึงอัปเดตล่าสุด
git checkout -b my-change             # แตกสาขาใหม่
git add .
git commit -m "อธิบายสิ่งที่แก้"
git push -u origin my-change          # ส่งขึ้น GitHub แล้วเปิด Pull Request
```

> 🔐 **อย่า commit รหัสผ่าน** (`AW_PASSWORD`, hash, pepper หรือไฟล์ `.env`) ลงรีโป ให้ตั้งใน Environment Variables ของโฮสต์เท่านั้น

---

<a id="-english"></a>
## 🇬🇧 English

### What is AnyaWave?

AnyaWave is a **Lavalink v4-compatible audio server** written in **Rust**. It plays music for your Discord bot, and the Lavalink client you already use can connect to it. It is light and fast, and fits low-cost hosts such as Render.

### New in v.1.3

- 🆕 **AnyaWave API v.1.3** (preview, served under `/v5`), alongside v4: server-side queue, undo, sleep timer, snapshots, and a WebSocket for events and commands. See [docs/api-v5.md](docs/api-v5.md).
- 🔌 **Remote plugins** in any language. See [docs/plugin-protocol.md](docs/plugin-protocol.md).
- 🎵 More sources: Deezer, Tidal, Audius, Bandcamp, QQ Music, JOOX, Amazon Music, radio and Mixcloud.
- 📝 **An easy log in 3 languages** (English, Thai, Spanish): `AW_LOG_LANG=en`, one short line for each thing that happens. The detailed log is still there for hard problems. See [LOGGING.md](LOGGING.md).

### Features

- 🔌 **Lavalink v4 API (4.2.0)**: REST and WebSocket, with DAVE voice support
- 🎚️ **Audio filters**: volume, equalizer, karaoke, timescale, tremolo, vibrato, distortion, rotation, channelMix, lowPass, preamp, parametricEq, stereo, echo, reverb, compressor, limiter, preset
- 🔀 **Crossfade and gapless**: AnyaWave extras (send `crossfade` and `nextTrack` when updating a player)
- 🎧 **Hi-fi streaming** over HTTP (`/hifi/stream`) in several tiers (`efficient`, `high`, `lossless`, `hires`, `studio`) as FLAC / ALAC / WAV, up to 32-bit / 768 kHz when the source has it. Requires ffmpeg.
- 🧩 **Plugin system**: one file per source plugin, easy to extend
  - **SoundCloud** is always on: audio and metadata (links, playlists, `scsearch:`)
  - **YouTube / YouTube Music / Spotify / Apple Music** are metadata-only; the engine finds the best SoundCloud match and plays that audio
- 🛡️ **Security**: two password modes, a lock after repeated wrong passwords (HTTP 429), secrets never printed to logs
- 📋 **Readable startup log** with only what you have to know and a "How to fix" hint for every failure (`AW_LOG_FORMAT=full` lists every setting)
- ♻️ **Graceful shutdown**: on SIGTERM it closes voice connections first (good for Render deploys)

### Set the password (required)

**You must set exactly one of the two options below, otherwise the server will not start.** There is no default password and no auto-generated password.

| Mode | Variable | Best for | Notes |
|---|---|---|---|
| 1. Plain text | `AW_PASSWORD` | Quick start | Works like Lavalink's `password:` setting. Empty, spaces-only and `youshallnotpass` are refused. |
| 2. Argon2id hash | `AW_PASSWORD_HASH` | Safer storage | The server keeps only the hash, never the real password. |

- If both are set, `AW_PASSWORD_HASH` is used and `AW_PASSWORD` is ignored (with a warning in the log).
- `AW_PEPPER` (optional, mode 2 only) must be 16+ characters and must be the same value used when the hash was created. Changing it later makes every login fail, so create a new hash.
- Hashes that are not `argon2id` or are too weak (memory < 19 MiB or iterations < 2) are rejected.
- A random password of 20+ characters is recommended.

**Create a hash (mode 2):**

```bash
printf '%s' 'your-long-random-password-here' | aw-server --make-hash
# with a pepper:
printf '%s' '...' | AW_PEPPER='random-16+-chars' aw-server --make-hash
```

Put the printed `$argon2id$...` line into `AW_PASSWORD_HASH` (wrap it in single quotes in a shell, because it contains `$`).

**No shell (for example phone + Render):** set `AW_SETUP_PASSWORD` (and `AW_PEPPER` if you use one) and deploy. The hash is printed in the log. Copy it into `AW_PASSWORD_HASH`, **delete `AW_SETUP_PASSWORD`**, then redeploy (in this mode the server does not start).

### Installation

**1) Get the code with Git**

```bash
git clone https://github.com/AnyaWave-Team/anyawave-native.git
cd anyawave-native
```

**2) Pick a way to run it**

**Docker (recommended)**

```bash
docker build -t anyawave .
docker run -p 10000:10000 -e AW_PASSWORD='your-password' anyawave
```

**Cargo (build it yourself)**

Needs Rust, `build-essential`, `cmake`, `pkg-config`, `libopus-dev`, `clang`, and `ffmpeg` (for hi-fi).

```bash
cargo build --release -p aw-server
AW_PASSWORD='your-password' PORT=2333 ./target/release/aw-server
```

**Render**

1. Create a Web Service from this repo (it uses the included `Dockerfile`).
2. Add the environment variable `AW_PASSWORD` or `AW_PASSWORD_HASH`.
3. Set the Health Check Path to `/health`.
4. Smallest plan (0.1 CPU / 512 MB) with many rooms: add `AW_PACKET_MS=60`, and listen to your own bot with it first.

**How many rooms does 0.1 CPU carry?** (measured on an AMD EPYC core limited to 10 %, 512 MB, `AW_PACKET_MS=60`)

| Rooms | Different songs at that moment | Result |
|---|---|---|
| 50 | 5 | smooth, stereo at 128 kbit/s |
| 20 | 8 | smooth, stereo at about 80 kbit/s |
| 50 | 15 | smooth, in mono at 64 kbit/s |
| 20 | 20 | the limit: mono at 64 kbit/s, and a few short gaps (0.3 to 0.6 s) while all rooms start a new song at the same time |
| 50 | 50 (all of them new) | too much: it stutters |

What costs CPU is the number of new songs that are encoded at the same time, not the number of rooms. When there is too little CPU the quality goes down step by step (to mono at 64 kbit/s at the lowest) and comes back when there is time (a song encoded in a hurry is encoded again the next time it is played and there is time). A room with filters (other than a lower volume) is encoded by itself.

### Environment variables

| Variable | Default | Meaning |
|---|---|---|
| `AW_PASSWORD` | none | Plain-text password (mode 1) |
| `AW_PASSWORD_HASH` | none | Argon2id hash (mode 2) |
| `AW_PEPPER` | unset | Optional pepper for the hash (16+ characters) |
| `PORT` | `2333` (Docker: `10000`) | Port the server listens on |
| `AW_LOG_LANG` | system language | Language of the log: `en`, `th`, `es` |
| `AW_LOG_FORMAT` | `easy` | `easy` = short lines for people, `full` = technical. See [LOGGING.md](LOGGING.md) |
| `AW_LIGHT` | off | `on` = light mode: as little CPU as possible, still at 192 kbit/s. Everything on one core until that is nearly full, a song that is played more than once is not encoded every time (kept for two minutes, up to 32 MB more memory), finding a new song takes about half the CPU, and only the next track of a playlist is looked up ahead. Packets go out two at a time every 40 ms (`AW_SEND_MS=20` = one at a time), and hi-fi `tier=high` sends an MP3 source as MP3 (`audio/mpeg`) and the AAC of an M4A file as it is, instead of encoding them again. Rooms use AnyaWave's own Opus encoder (on a CPU with AVX2), which keeps only the loudness of what lies above 15.6 kHz, not its detail (`AW_COMPLEXITY=0` = libopus, which keeps it and takes more CPU). `AW_QUALITY` is not used |
| `AW_MAX` | off | `on` = max mode: the best sound there is, for more CPU time, memory and traffic. Rooms get 510 kbit/s (Opus complexity 10). The level goes down a little before a peak that is too loud, so nothing is cut off where it is played (in the other modes the peaks of a loud master are). 44.1 → 48 kHz is converted with more care. The FLAC/WAV original of a song from the Internet Archive is played in rooms too, if there is one and it comes fast enough. The search goes on until an upload is found that reaches 19 kHz (measured in the sound, whatever bitrate the file claims). Whole songs are kept in memory while they play (96 MB each at most), and hi-fi `tier=high` sends MP3 as MP3 (`audio/mpeg`). A room takes about twice the CPU time of `AW_QUALITY=max`. `AW_QUALITY` and `AW_SONG_CACHE_MB` are not used. Not together with `AW_LIGHT` (that one wins), and not on a host with less than half a core |
| `AW_QUALITY` | 192 kbit/s (144 on a small host) | Quality of the audio sent to Discord: `eco` = 64, `high` = 320, `max` = 510 kbit/s (the most Opus can do, about 230 MB per hour and room). More takes more traffic: 192 is about 86 MB per hour and room, 128 is 58 MB |
| `AW_BITRATE` | unset | Bitrate in bit/s, instead of the one of `AW_QUALITY`. `128000` = as before |
| `AW_HIFI_MAX` | `2` | Maximum simultaneous hi-fi streams |
| `AW_HIFI_URL_KEY` | off | `on` = `/hifi/stream` takes the password in the URL (`?key=`) as before. Not advised, URLs end up in logs: use a link from `/hifi/link` ([docs/api.md](docs/api.md)) |
| `AW_MAX_PLAYERS` | `0` (no limit) | Maximum number of players |
| `AW_PLUGINS` | `youtube,youtubemusic,spotify,applemusic,deezer,tidal,audius,bandcamp,qqmusic,joox,amazonmusic,radio,mixcloud` | Plugins to load (SoundCloud is always on) |
| `AW_YOUTUBE_MAX_TRACKS` | `200` | Most tracks taken from one YouTube playlist (up to 1000) |
| `AW_YOUTUBE_LINK_LIST` | `on` | `off` = a `watch?v=..&list=..` link gives only the video, not its playlist |
| `AW_SOUND_CHECK` | `on` | Compares uploads with the official 30 s preview to pick a true copy. `off` = by name only, `strict` = play nothing when only other versions are found |
| `AW_ARCHIVE` | `on` | Also look for a true copy in the Internet Archive (archive.org), by the name of the song and of its album, when SoundCloud and Audius have not shown one. `off` = do not |
| `AW_FRAME_MS` | `20` | Length of the voice packets sent to Discord: `20`, `10` or `5` ms (`10` and `5` are experimental and use more network and CPU, see `application.yml`) |
| `AW_PACKET_MS` | `20` | `60` = three packets go out as one: the very same audio with a third of the datagrams, for small hosts with many rooms (a lost datagram then costs 60 ms of sound, not 20) |
| `AW_CPU_LIMIT` | read from the container | Cores the server may use, for example `0.1`. Below `0.5` = small host mode (`0` = no limit) |
| `AW_SONG_CACHE_MB` | small host: 1/4 of the memory, `128` at most / light mode: `32` / others: `0` | Memory for encoded songs: a song is encoded once and shared by all rooms (`0` = off; nothing is written to disk) |
| `AW_ONE_CORE` | `1` | Small hosts and the light mode only: all threads stay on one core, which takes less CPU. The light mode takes more cores by itself once that one is nearly full (`0` = off) |
| `AW_KEEP_WARM_MIN` | `30` | QQ Music and JOOX are far away: for how many minutes after the last link (or the start) a connection to them is kept, which makes links up to a second faster (`0` = off) |
| `AW_APPLE_COUNTRY` | `us` | Apple Music storefront |

### Connect your bot

Configure your Lavalink client like this:

- **Host:** your server's domain or IP
- **Port:** the port you set (for example `443` behind HTTPS on Render)
- **Password:** the real password you chose (not the hash)
- **Secure:** `true` when using HTTPS/WSS

> ⚠️ Lavalink clients send the password in plain text, so always connect over **HTTPS/WSS**.

### Known limits

- YouTube Music opens songs, albums, playlists, artists (their top songs) and radios (`list=RDAMVM...`), and searches with `ytmsearch:`. For a music video the length of its song is used to find the audio.
- YouTube, YouTube Music and Spotify read public pages (unofficial), so they can break when the site layout changes, and your host's IP may be blocked.
- Spotify `spsearch:` needs `AW_SPOTIFY_CLIENT_ID` and `AW_SPOTIFY_CLIENT_SECRET`; playlists/albums return about the first 50 tracks.
- An upload that was slowed or sped up is compared at the song's own speed. If it is a true copy then, and there is none at the right speed, it plays with the change undone.
- When neither SoundCloud nor Audius has a true copy, the upload that sounds closest plays, then the closest name, which can be a cover or another version (`AW_SOUND_CHECK=strict` refuses it), a player waits for a true copy for 8 seconds at most (about 2 as a rule), then the best so far plays and the search goes on for the next time (a small host with less than half a core cannot listen that fast: at first it goes by the source, the name and the length of the uploads), and preview-only results play 30 seconds.

### Git: the basics

```bash
git pull                              # get the latest changes
git checkout -b my-change             # create a new branch
git add .
git commit -m "describe what you changed"
git push -u origin my-change          # push to GitHub, then open a Pull Request
```

> 🔐 **Never commit passwords** (`AW_PASSWORD`, hashes, pepper or `.env` files). Set them only in your host's environment variables.

---

<a id="-español"></a>
## 🇪🇸 Español

### ¿Qué es AnyaWave?

AnyaWave es un **servidor de audio compatible con Lavalink v4** escrito en **Rust**. Reproduce música para tu bot de Discord, y el cliente de Lavalink que ya usas puede conectarse. Es ligero y rápido, y encaja en hosts económicos como Render.

### Novedades de v.1.3

- 🆕 **AnyaWave API v.1.3** (preview, en `/v5`), junto a v4: cola en el servidor, deshacer, temporizador de apagado, snapshots y un WebSocket para eventos y comandos. Ver [docs/api-v5.md](docs/api-v5.md).
- 🔌 **Plugins externos** en cualquier lenguaje. Ver [docs/plugin-protocol.md](docs/plugin-protocol.md).
- 🎵 Más fuentes: Deezer, Tidal, Audius, Bandcamp, QQ Music, JOOX, Amazon Music, radio y Mixcloud.
- 📝 **Un log fácil en 3 idiomas** (español, inglés, tailandés): `AW_LOG_LANG=es`, una línea corta por cada cosa que pasa. El log detallado sigue ahí para los problemas difíciles. Ver [LOGGING.md](LOGGING.md).

### Características

- 🔌 **API de Lavalink v4 (4.2.0)**: REST y WebSocket, con soporte de voz DAVE
- 🎚️ **Filtros de audio**: volume, equalizer, karaoke, timescale, tremolo, vibrato, distortion, rotation, channelMix, lowPass, preamp, parametricEq, stereo, echo, reverb, compressor, limiter, preset
- 🔀 **Crossfade y gapless**: extras de AnyaWave (envía `crossfade` y `nextTrack` al actualizar un player)
- 🎧 **Streaming hi-fi** por HTTP (`/hifi/stream`) en varios niveles (`efficient`, `high`, `lossless`, `hires`, `studio`) como FLAC / ALAC / WAV, hasta 32 bits / 768 kHz si la fuente los tiene. Requiere ffmpeg.
- 🧩 **Sistema de plugins**: un archivo por plugin de fuente, fácil de ampliar
  - **SoundCloud** siempre activo: audio y metadatos (enlaces, listas, `scsearch:`)
  - **YouTube / YouTube Music / Spotify / Apple Music** solo metadatos; el motor busca la mejor coincidencia en SoundCloud y reproduce ese audio
- 🛡️ **Seguridad**: dos modos de contraseña, bloqueo tras varias contraseñas incorrectas (HTTP 429), nunca imprime secretos en los logs
- 📋 **Log de arranque legible** solo con lo que hace falta saber y una pista "Cómo arreglarlo" en cada fallo (`AW_LOG_FORMAT=full` muestra todos los ajustes)
- ♻️ **Apagado ordenado**: con SIGTERM cierra primero las conexiones de voz (ideal para despliegues en Render)

### Configura la contraseña (obligatorio)

**Debes definir una de las dos opciones; si no, el servidor no arranca.** No hay contraseña por defecto ni se genera una automáticamente.

| Modo | Variable | Ideal para | Notas |
|---|---|---|---|
| 1. Texto plano | `AW_PASSWORD` | Empezar rápido | Funciona como el `password:` de Lavalink. Se rechazan vacío, solo espacios y `youshallnotpass`. |
| 2. Hash Argon2id | `AW_PASSWORD_HASH` | Más seguro | El servidor guarda solo el hash, nunca la contraseña real. |

- Si defines ambas, se usa `AW_PASSWORD_HASH` y se ignora `AW_PASSWORD` (con una advertencia en el log).
- `AW_PEPPER` (opcional, solo modo 2) debe tener 16+ caracteres y ser el mismo valor con el que se creó el hash. Si lo cambias después, todos los inicios de sesión fallarán: crea un hash nuevo.
- Se rechazan los hashes que no sean `argon2id` o que sean demasiado débiles (memoria < 19 MiB o iteraciones < 2).
- Se recomienda una contraseña aleatoria de 20+ caracteres.

**Crear un hash (modo 2):**

```bash
printf '%s' 'tu-contraseña-larga-y-aleatoria' | aw-server --make-hash
# con pepper:
printf '%s' '...' | AW_PEPPER='aleatorio-de-16+-caracteres' aw-server --make-hash
```

Pon la línea `$argon2id$...` que se imprime en `AW_PASSWORD_HASH` (en una shell, enciérrala entre comillas simples porque contiene `$`).

**Sin shell (por ejemplo, móvil + Render):** define `AW_SETUP_PASSWORD` (y `AW_PEPPER` si lo usas) y despliega. El hash aparece en el log. Cópialo en `AW_PASSWORD_HASH`, **borra `AW_SETUP_PASSWORD`** y vuelve a desplegar (en este modo el servidor no arranca).

### Instalación

**1) Obtén el código con Git**

```bash
git clone https://github.com/AnyaWave-Team/anyawave-native.git
cd anyawave-native
```

**2) Elige cómo ejecutarlo**

**Docker (recomendado)**

```bash
docker build -t anyawave .
docker run -p 10000:10000 -e AW_PASSWORD='tu-contraseña' anyawave
```

**Cargo (compilar tú mismo)**

Necesitas Rust, `build-essential`, `cmake`, `pkg-config`, `libopus-dev`, `clang` y `ffmpeg` (para hi-fi).

```bash
cargo build --release -p aw-server
AW_PASSWORD='tu-contraseña' PORT=2333 ./target/release/aw-server
```

**Render**

1. Crea un Web Service desde este repositorio (usa el `Dockerfile` incluido).
2. Añade la variable de entorno `AW_PASSWORD` o `AW_PASSWORD_HASH`.
3. Pon el Health Check Path en `/health`.

### Variables de entorno

| Variable | Por defecto | Significado |
|---|---|---|
| `AW_PASSWORD` | ninguna | Contraseña en texto plano (modo 1) |
| `AW_PASSWORD_HASH` | ninguna | Hash Argon2id (modo 2) |
| `AW_PEPPER` | sin definir | Pepper opcional para el hash (16+ caracteres) |
| `PORT` | `2333` (Docker: `10000`) | Puerto en el que escucha el servidor |
| `AW_LOG_LANG` | idioma del sistema | Idioma del log: `es`, `en`, `th` |
| `AW_LOG_FORMAT` | `easy` | `easy` = líneas cortas para personas, `full` = técnico. Ver [LOGGING.md](LOGGING.md) |
| `AW_LIGHT` | no | `on` = modo ligero: la menor CPU posible, aún a 192 kbit/s. Todo en un núcleo, una canción que se repite no se codifica cada vez (se guarda dos minutos, hasta 32 MB más de memoria), encontrar una canción nueva usa cerca de la mitad de CPU y solo se busca por adelantado la siguiente pista de una lista. Los paquetes salen de dos en dos cada 40 ms (`AW_SEND_MS=20` = de uno en uno), y hi-fi `tier=high` envía una fuente MP3 como MP3 (`audio/mpeg`) y el AAC de un archivo M4A tal cual, sin codificarlos otra vez. Las salas usan el codificador Opus propio de AnyaWave (en una CPU con AVX2), que por encima de 15,6 kHz guarda solo el volumen, no el detalle (`AW_COMPLEXITY=0` = libopus, que lo guarda y usa más CPU). No se usa `AW_QUALITY` |
| `AW_MAX` | no | `on` = modo max: el mejor sonido posible, a cambio de más CPU, memoria y tráfico. Las salas reciben 510 kbit/s (Opus con complejidad 10). El nivel baja un poco antes de un pico demasiado fuerte, así nada se recorta al reproducirlo (en los otros modos se recortan los picos de un máster fuerte). La conversión de 44,1 a 48 kHz es más cuidada. El original FLAC/WAV de una canción de Internet Archive suena también en las salas, si existe y llega con suficiente rapidez. La búsqueda sigue hasta encontrar un archivo que llegue a 19 kHz (medido en el sonido, diga lo que diga su bitrate). Las canciones enteras se guardan en memoria mientras suenan (96 MB cada una como mucho), y hi-fi `tier=high` envía MP3 como MP3 (`audio/mpeg`). Una sala usa cerca del doble de CPU que con `AW_QUALITY=max`. No se usan `AW_QUALITY` ni `AW_SONG_CACHE_MB`. No se combina con `AW_LIGHT` (gana ese), ni funciona en un servidor con menos de medio núcleo |
| `AW_QUALITY` | 192 kbit/s (144 en un servidor pequeño) | Calidad del audio enviado a Discord: `eco` = 64, `high` = 320, `max` = 510 kbit/s (lo máximo de Opus, unos 230 MB por hora y sala). Más calidad usa más tráfico: 192 son unos 86 MB por hora y sala, 128 son 58 MB |
| `AW_BITRATE` | sin definir | Bitrate en bit/s, en lugar del de `AW_QUALITY`. `128000` = como antes |
| `AW_HIFI_MAX` | `2` | Máximo de streams hi-fi simultáneos |
| `AW_HIFI_URL_KEY` | apagado | `on` = `/hifi/stream` acepta la contraseña en la URL (`?key=`) como antes. No se recomienda, las URL quedan en los registros: usa un enlace de `/hifi/link` ([docs/api.md](docs/api.md)) |
| `AW_MAX_PLAYERS` | `0` (sin límite) | Máximo de players |
| `AW_PLUGINS` | `youtube,youtubemusic,spotify,applemusic,deezer,tidal,audius,bandcamp,qqmusic,joox,amazonmusic,radio,mixcloud` | Plugins que se cargan (SoundCloud siempre activo) |
| `AW_YOUTUBE_MAX_TRACKS` | `200` | Máximo de pistas por playlist de YouTube (hasta 1000) |
| `AW_YOUTUBE_LINK_LIST` | `on` | `off` = un enlace `watch?v=..&list=..` da solo el vídeo, no su playlist |
| `AW_APPLE_COUNTRY` | `us` | Tienda (storefront) de Apple Music |

### Conectar tu bot

Configura tu cliente de Lavalink así:

- **Host:** el dominio o la IP de tu servidor
- **Puerto:** el que definiste (por ejemplo `443` detrás de HTTPS en Render)
- **Contraseña:** la contraseña real que elegiste (no el hash)
- **Secure:** `true` si usas HTTPS/WSS

> ⚠️ Los clientes de Lavalink envían la contraseña en texto plano, así que conéctate siempre por **HTTPS/WSS**.

### Límites conocidos

- YouTube Music abre canciones, álbumes, playlists, artistas (sus canciones más populares) y radios (`list=RDAMVM...`), y busca con `ytmsearch:`. Para un videoclip se usa la duración de su canción al buscar el audio.
- YouTube, YouTube Music y Spotify leen páginas públicas (no oficial), por lo que pueden fallar si cambia el diseño del sitio, y la IP de tu host podría ser bloqueada.
- `spsearch:` de Spotify necesita `AW_SPOTIFY_CLIENT_ID` y `AW_SPOTIFY_CLIENT_SECRET`; las listas y álbumes devuelven aproximadamente las primeras 50 canciones.
- La coincidencia en SoundCloud puede elegir una versión equivocada (remixes, canciones con el mismo nombre), y los resultados solo de vista previa duran 30 segundos.

### Git: lo básico

```bash
git pull                              # obtener los últimos cambios
git checkout -b mi-cambio             # crear una rama nueva
git add .
git commit -m "describe lo que cambiaste"
git push -u origin mi-cambio          # subir a GitHub y abrir un Pull Request
```

> 🔐 **Nunca subas contraseñas** (`AW_PASSWORD`, hashes, pepper ni archivos `.env`) al repositorio. Defínelas solo en las variables de entorno de tu host.
>anyawave
