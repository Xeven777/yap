import Pill from "./Pill.svelte";
import { mount } from "svelte";
import "./tokens.css";
import "./fonts.css";

const app = mount(Pill, { target: document.getElementById("pill-app")! });
export default app;
