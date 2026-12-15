## Project
Oído is a language learning tool for intermediate speakers who want to improve their listening comprehension. 

You can upload audio or video files that you personally enjoy. An AI model will transcribe the file's audio creating a transcript, as well as translating the transcript in your native language. So you will have a timed transcript in both the language you want to learn and your native language. Then it will split the file into logical segments, each segment being roughly 30 seconds.

The audio or video will now be stored in a library that you can access anytime. And the way to practice your reading comprehension is to try to listen to each clip and trying your best to understand what is being said. If you have trouble you can open the transcript, and if you still have trouble you can open the native translation.

## Techstack
Rust for backend
PostgreSQL for database
Svelte + Vite for frontend
Docker compose

## Architecture
./web for the frontend
./src for the backend

## Run locally

1. Copy `.env.example` to `.env` and set `DEEPGRAM_API_KEY`.
2. Run `docker compose up --build` and open [Oído](http://127.0.0.1:8080). If you change `OIDO_PUBLIC_PORT`, open the matching port.
3. Open **ChatGPT** in the header, choose **Continue with ChatGPT**, and allow Oído to use your eligible ChatGPT plan for English translation.
4. Add an audio or video file up to 512 MiB. Once Spanish clips are available, you can practice while English translations finish. Each new clip starts with both texts hidden.

Oído stores browser-ready MP3 or MP4 files in the local media volume and keeps your timings, Spanish transcripts, and English translations in PostgreSQL. FFmpeg prepares playback and extracts the audio for Deepgram. ChatGPT receives transcript text for translation. Completed translations are saved in batches so a retry can pick up where it stopped.

For local development outside Docker, install FFmpeg and PostgreSQL, run `npm ci --prefix web` and `npm run build --prefix web`, then start the backend with `cargo run --locked`. Set `DATABASE_URL` to a local PostgreSQL database and export `DEEPGRAM_API_KEY` in the same shell. The backend serves the built frontend on port 8080 by default.

## Access Oído over Tailscale

On the host, choose a free HTTPS port and set `OIDO_SERVE_ORIGIN` in `.env` to the exact Tailscale URL, such as `https://device.example.ts.net:8443`. Then run the following commands.

```sh
docker compose up -d --build
sudo tailscale serve --bg --https=8443 http://127.0.0.1:8080
```

Use the port from `OIDO_PUBLIC_PORT` for the loopback target if you changed it. Open the HTTPS URL from a device that has access through your tailnet. Complete ChatGPT sign-in from Oído’s local address on the host. The connected account and media library are shared with the tailnet devices that can reach this URL.
