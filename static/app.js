// DevSquad interface logic.
// State: which project and channel are open. The page refreshes the
// open channel, tasks and agents every few seconds (simple polling).

const state = {
  projects: [],
  channels: [],
  projectId: null,
  channelId: null,
  lastMessageId: 0,
};

const $ = (id) => document.getElementById(id);

async function api(path, options = {}) {
  const response = await fetch(path, {
    headers: { "Content-Type": "application/json" },
    ...options,
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) {
    throw new Error(data.error || `request failed: ${response.status}`);
  }
  return data;
}

function escapeHtml(text) {
  const div = document.createElement("div");
  div.textContent = text;
  return div.innerHTML;
}

function formatTime(epochSeconds) {
  return new Date(epochSeconds * 1000).toLocaleString([], {
    day: "numeric", month: "short", hour: "2-digit", minute: "2-digit",
  });
}

function lastSeenText(epochSeconds) {
  if (!epochSeconds) return "never seen yet";
  const minutes = Math.floor((Date.now() / 1000 - epochSeconds) / 60);
  if (minutes < 1) return "active just now";
  if (minutes < 60) return `last seen ${minutes} min ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `last seen ${hours} h ago`;
  return `last seen ${Math.floor(hours / 24)} d ago`;
}

// ------------------------------------------------------------------ projects

async function loadProjects() {
  state.projects = await api("/api/projects");
  const list = $("project-list");
  list.innerHTML = "";
  for (const project of state.projects) {
    const button = document.createElement("button");
    button.textContent = project.name;
    button.className = project.id === state.projectId ? "active" : "";
    button.onclick = () => openProject(project.id);
    list.appendChild(button);
  }
  if (state.projects.length === 0) {
    list.innerHTML = '<div class="empty-note">No projects yet.<br>Click + to create one.</div>';
  }
}

async function openProject(projectId) {
  state.projectId = projectId;
  state.channelId = null;
  await loadProjects();
  await loadChannels();
  await Promise.all([loadTasks(), loadAgents()]);
}

$("new-project").onclick = async () => {
  const name = prompt("Project name:");
  if (!name) return;
  const description = prompt("Short description (optional):") || "";
  const created = await api("/api/projects", {
    method: "POST",
    body: JSON.stringify({ name, description }),
  });
  await openProject(created.id);
};

// ------------------------------------------------------------------ channels

async function loadChannels() {
  if (!state.projectId) return;
  state.channels = await api(`/api/projects/${state.projectId}/channels`);
  const list = $("channel-list");
  list.innerHTML = "";
  for (const channel of state.channels) {
    const button = document.createElement("button");
    button.innerHTML = `<span class="hash">#</span>${escapeHtml(channel.name)}`;
    button.className = channel.id === state.channelId ? "active" : "";
    button.onclick = () => openChannel(channel.id);
    list.appendChild(button);
  }
  // Open #general by default when entering a project.
  if (!state.channelId && state.channels.length > 0) {
    const general = state.channels.find((c) => c.name === "general") || state.channels[0];
    await openChannel(general.id);
  }
}

async function openChannel(channelId) {
  state.channelId = channelId;
  state.lastMessageId = 0;
  const channel = state.channels.find((c) => c.id === channelId);
  if (channel) {
    $("chat-title").textContent = `#${channel.name}`;
    $("chat-purpose").textContent = channel.purpose || "";
  }
  $("message-input").disabled = false;
  $("message-form").querySelector("button").disabled = false;
  await loadChannels();
  await loadMessages(true);
}

$("new-channel").onclick = async () => {
  if (!state.projectId) return alert("Create or pick a project first.");
  const name = prompt("Channel name (one word, like the others):");
  if (!name) return;
  const purpose = prompt("What is this channel for? (optional)") || "";
  try {
    const created = await api(`/api/projects/${state.projectId}/channels`, {
      method: "POST",
      body: JSON.stringify({ name, purpose }),
    });
    state.channelId = null;
    await loadChannels();
    await openChannel(created.id);
  } catch (error) {
    alert(error.message);
  }
};

// ------------------------------------------------------------------ messages

async function loadMessages(scrollToBottom = false) {
  if (!state.channelId) return;
  const messages = await api(`/api/channels/${state.channelId}/messages`);
  const box = $("messages");
  const newestId = messages.length ? messages[messages.length - 1].id : 0;
  if (newestId === state.lastMessageId && !scrollToBottom) return;
  state.lastMessageId = newestId;

  if (messages.length === 0) {
    box.innerHTML = '<div class="empty-note">No messages yet. Say hello to your squad.</div>';
    return;
  }
  box.innerHTML = messages.map((message) => `
    <div class="message">
      <div class="meta">
        <span class="author ${escapeHtml(message.author_type)}">${escapeHtml(message.author_name)}</span>
        <span class="time">${formatTime(message.created_at)}</span>
      </div>
      <div class="body">${escapeHtml(message.body)}</div>
    </div>`).join("");
  box.scrollTop = box.scrollHeight;
}

$("message-form").onsubmit = async (event) => {
  event.preventDefault();
  const input = $("message-input");
  const body = input.value.trim();
  if (!body || !state.channelId) return;
  input.value = "";
  await api(`/api/channels/${state.channelId}/messages`, {
    method: "POST",
    body: JSON.stringify({ body }),
  });
  await loadMessages(true);
};

// --------------------------------------------------------------------- tasks

async function loadTasks() {
  if (!state.projectId) return;
  const tasks = await api(`/api/projects/${state.projectId}/tasks`);
  const list = $("task-list");
  if (tasks.length === 0) {
    list.innerHTML = '<div class="empty-note">No tasks yet.</div>';
    return;
  }
  list.innerHTML = "";
  for (const task of tasks) {
    const div = document.createElement("div");
    div.className = "task";
    let html = `
      <div class="task-title">#${task.id} ${escapeHtml(task.title)}
        <span class="status status-${escapeHtml(task.status)}">${escapeHtml(task.status)}</span>
      </div>
      <div class="task-meta">${task.assignee ? "Working: " + escapeHtml(task.assignee) : "Unassigned"}</div>`;
    if (task.description) {
      html += `<div class="task-meta">${escapeHtml(task.description)}</div>`;
    }
    if (task.status === "review" && task.submission) {
      html += `<div class="submission">${escapeHtml(task.submission)}</div>`;
    }
    div.innerHTML = html;
    if (task.status === "review") {
      const actions = document.createElement("div");
      actions.className = "task-actions";
      const approve = document.createElement("button");
      approve.className = "approve";
      approve.textContent = "Approve";
      approve.onclick = () => setTaskStatus(task.id, "done");
      const sendBack = document.createElement("button");
      sendBack.className = "send-back";
      sendBack.textContent = "Send back";
      sendBack.onclick = () => setTaskStatus(task.id, "building");
      actions.append(approve, sendBack);
      div.appendChild(actions);
    }
    list.appendChild(div);
  }
}

async function setTaskStatus(taskId, status) {
  await api(`/api/tasks/${taskId}/status`, {
    method: "POST",
    body: JSON.stringify({ status }),
  });
  await loadTasks();
}

$("new-task").onclick = async () => {
  if (!state.projectId) return alert("Create or pick a project first.");
  const title = prompt("Task title:");
  if (!title) return;
  const description = prompt("Description (optional):") || "";
  await api(`/api/projects/${state.projectId}/tasks`, {
    method: "POST",
    body: JSON.stringify({ title, description }),
  });
  await loadTasks();
};

// -------------------------------------------------------------------- agents

async function loadAgents() {
  if (!state.projectId) return;
  const agents = await api(`/api/projects/${state.projectId}/agents`);
  const list = $("agent-list");
  if (agents.length === 0) {
    list.innerHTML = '<div class="empty-note">No agents yet.<br>Click + to add one.</div>';
    return;
  }
  list.innerHTML = "";
  for (const agent of agents) {
    const div = document.createElement("div");
    div.className = "agent";
    div.innerHTML = `
      <div>
        <span class="agent-name">${escapeHtml(agent.name)}</span>
        <span class="agent-seen">${lastSeenText(agent.last_seen_at)}</span>
      </div>`;
    if (agent.member) {
      const tag = document.createElement("span");
      tag.className = "member-tag";
      tag.textContent = "in project";
      div.appendChild(tag);
    } else {
      const add = document.createElement("button");
      add.textContent = "Add";
      add.onclick = async () => {
        await api(`/api/projects/${state.projectId}/agents`, {
          method: "POST",
          body: JSON.stringify({ agent_id: agent.id }),
        });
        await loadAgents();
      };
      div.appendChild(add);
    }
    list.appendChild(div);
  }
}

$("new-agent").onclick = async () => {
  if (!state.projectId) return alert("Create or pick a project first.");
  const name = prompt("Agent name (for example: Astro):");
  if (!name) return;
  try {
    const created = await api("/api/agents", {
      method: "POST",
      body: JSON.stringify({ name, project_id: state.projectId }),
    });
    $("token-value").textContent = created.token;
    $("token-dialog").classList.remove("hidden");
    await loadAgents();
  } catch (error) {
    alert(error.message);
  }
};

$("token-copy").onclick = async () => {
  await navigator.clipboard.writeText($("token-value").textContent).catch(() => {});
  $("token-copy").textContent = "Copied";
  setTimeout(() => { $("token-copy").textContent = "Copy token"; }, 1500);
};
$("token-close").onclick = () => $("token-dialog").classList.add("hidden");

// ---------------------------------------------------------------------- start

(async () => {
  await loadProjects();
  if (state.projects.length > 0) {
    await openProject(state.projects[0].id);
  }
  // Poll for new messages, tasks and agent activity.
  setInterval(async () => {
    try {
      await loadMessages();
      await loadTasks();
      await loadAgents();
    } catch (_) {
      // Server briefly unreachable; try again next tick.
    }
  }, 3000);
})();
