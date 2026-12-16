(function () {
  var shell = document.getElementById("keeper-shell");
  var form = document.getElementById("keeper-form");
  var input = document.getElementById("keeper-question-input");
  var chatIdInput = document.getElementById("keeper-chat-id-input");
  var submitBtn = document.getElementById("keeper-submit-btn");
  var statusEl = document.getElementById("keeper-stream-status");
  var errorEl = document.getElementById("keeper-error-alert");
  var threadEl = document.getElementById("keeper-thread");
  var emptyEl = document.getElementById("keeper-empty");
  var chatListEl = document.getElementById("keeper-chat-list");
  var chatTitleEl = document.getElementById("keeper-chat-title");
  var modelPill = document.getElementById("keeper-model-pill");

  if (!form || !input || !threadEl || typeof window.fetch !== "function" || typeof window.ReadableStream === "undefined") {
    return;
  }

  var isSignedIn = shell && shell.getAttribute("data-signed-in") === "1";

  function getCsrfToken() {
    var meta = document.querySelector('meta[name="csrf-token"]');
    return meta ? (meta.getAttribute("content") || "").trim() : "";
  }

  function appendCsrfToAction(action, csrf) {
    if (!csrf) return action;
    var sep = action.indexOf("?") === -1 ? "?" : "&";
    return action + sep + "_csrf=" + encodeURIComponent(csrf);
  }

  function autoResizeInput() {
    input.style.height = "auto";
    input.style.height = Math.min(input.scrollHeight, 160) + "px";
  }

  input.addEventListener("input", autoResizeInput);
  autoResizeInput();

  function isSafeRelativeHref(href) {
    if (typeof href !== "string") return false;
    var trimmed = href.trim();
    if (!trimmed.startsWith("/") || trimmed.startsWith("//")) return false;
    for (var i = 0; i < trimmed.length; i++) {
      var code = trimmed.charCodeAt(i);
      if (code < 0x20 || code === 0x7f) return false;
    }
    return true;
  }

  function showError(msg) {
    if (!errorEl) return;
    errorEl.textContent = msg;
    errorEl.hidden = false;
  }

  function clearError() {
    if (!errorEl) return;
    errorEl.textContent = "";
    errorEl.hidden = true;
  }

  function scrollToBottom() {
    threadEl.scrollTop = threadEl.scrollHeight;
  }

  function appendCitationsOnly(parent, text, hrefByIndex) {
    var re = /\[(\d+(?:\s*,\s*\d+)*)\]/g;
    var last = 0;
    var match;
    while ((match = re.exec(text)) !== null) {
      if (match.index > last) {
        parent.appendChild(document.createTextNode(text.slice(last, match.index)));
      }
      var parts = match[1].split(",");
      var anyLinked = false;
      for (var k = 0; k < parts.length; k++) {
        var idx = parseInt(parts[k].trim(), 10);
        if (hrefByIndex[idx] && isSafeRelativeHref(hrefByIndex[idx])) {
          anyLinked = true;
        }
      }
      if (!anyLinked) {
        parent.appendChild(document.createTextNode(match[0]));
      } else {
        for (var j = 0; j < parts.length; j++) {
          if (j > 0) parent.appendChild(document.createTextNode(" "));
          var n = parseInt(parts[j].trim(), 10);
          var href = hrefByIndex[n];
          if (href && isSafeRelativeHref(href)) {
            var a = document.createElement("a");
            a.className = "keeper-cite-ref";
            a.setAttribute("href", href);
            a.textContent = "[" + n + "]";
            parent.appendChild(a);
          } else {
            parent.appendChild(document.createTextNode("[" + n + "]"));
          }
        }
      }
      last = match.index + match[0].length;
    }
    if (last < text.length) {
      parent.appendChild(document.createTextNode(text.slice(last)));
    }
  }

  function appendInlineMarkdown(parent, text, hrefByIndex) {
    var re = /(`[^`]+`|\*\*[^*]+\*\*)/g;
    var last = 0;
    var match;
    while ((match = re.exec(text)) !== null) {
      if (match.index > last) {
        appendCitationsOnly(parent, text.slice(last, match.index), hrefByIndex);
      }
      var token = match[0];
      if (token.startsWith("`") && token.endsWith("`")) {
        var codeEl = document.createElement("code");
        codeEl.textContent = token.slice(1, -1);
        parent.appendChild(codeEl);
      } else if (token.startsWith("**") && token.endsWith("**")) {
        var strongEl = document.createElement("strong");
        appendCitationsOnly(strongEl, token.slice(2, -2), hrefByIndex);
        parent.appendChild(strongEl);
      }
      last = match.index + token.length;
    }
    if (last < text.length) {
      appendCitationsOnly(parent, text.slice(last), hrefByIndex);
    }
  }

  function stripUnordered(line) {
    var t = line.trim();
    if (t.startsWith("- ") || t.startsWith("* ") || t.startsWith("\u2022 ")) {
      return t.slice(2);
    }
    return null;
  }

  function stripOrdered(line) {
    var m = /^\s*(\d{1,3})[.)]\s+(.*)$/.exec(line);
    return m ? { num: parseInt(m[1], 10), text: m[2] } : null;
  }

  function renderAnswerText(targetEl, rawText, hrefByIndex) {
    targetEl.replaceChildren();
    var normalized = (rawText || "").replace(/\r\n/g, "\n");
    if (!normalized.trim()) return;

    var lines = normalized.split("\n");
    var i = 0;
    while (i < lines.length) {
      var trimmed = lines[i].trim();
      if (!trimmed) { i++; continue; }

      if (trimmed.startsWith("```")) {
        i++;
        var codeLines = [];
        while (i < lines.length && !lines[i].trim().startsWith("```")) {
          codeLines.push(lines[i]);
          i++;
        }
        if (i < lines.length) i++;
        var pre = document.createElement("pre");
        var code = document.createElement("code");
        code.textContent = codeLines.join("\n");
        pre.appendChild(code);
        targetEl.appendChild(pre);
        continue;
      }

      if (trimmed.startsWith("### ") || trimmed.startsWith("## ") || trimmed.startsWith("# ")) {
        var h4 = document.createElement("h4");
        appendInlineMarkdown(h4, trimmed.replace(/^#{1,3}\s+/, ""), hrefByIndex);
        targetEl.appendChild(h4);
        i++;
        continue;
      }

      if (stripUnordered(trimmed) !== null) {
        var ul = document.createElement("ul");
        while (i < lines.length) {
          var uItem = stripUnordered(lines[i]);
          if (uItem === null) break;
          var li = document.createElement("li");
          appendInlineMarkdown(li, uItem, hrefByIndex);
          ul.appendChild(li);
          i++;
        }
        targetEl.appendChild(ul);
        continue;
      }

      var firstOrdered = stripOrdered(trimmed);
      if (firstOrdered !== null) {
        var ol = document.createElement("ol");
        if (firstOrdered.num > 1) ol.setAttribute("start", String(firstOrdered.num));
        while (i < lines.length) {
          var oItem = stripOrdered(lines[i]);
          if (oItem === null) break;
          var oli = document.createElement("li");
          appendInlineMarkdown(oli, oItem.text, hrefByIndex);
          ol.appendChild(oli);
          i++;
        }
        targetEl.appendChild(ol);
        continue;
      }

      var p = document.createElement("p");
      var firstLine = true;
      while (i < lines.length) {
        var t = lines[i].trim();
        if (!t || t.startsWith("```") || t.startsWith("# ") || t.startsWith("## ") || t.startsWith("### ") || stripUnordered(t) !== null || stripOrdered(t) !== null) {
          break;
        }
        if (!firstLine) p.appendChild(document.createElement("br"));
        firstLine = false;
        appendInlineMarkdown(p, lines[i], hrefByIndex);
        i++;
      }
      targetEl.appendChild(p);
    }
  }

  function addHiddenInput(formEl, name, value) {
    var inp = document.createElement("input");
    inp.type = "hidden";
    inp.name = name;
    inp.value = value || "";
    formEl.appendChild(inp);
  }

  function upsertSidebarChat(chatId, chatTitle) {
    if (!chatListEl || !chatId) return;
    var emptyRow = document.getElementById("keeper-chat-list-empty");
    if (emptyRow) emptyRow.remove();

    var rows = chatListEl.querySelectorAll(".keeper-chat-row");
    var existing = null;
    for (var i = 0; i < rows.length; i++) {
      rows[i].classList.remove("is-active");
      if (rows[i].getAttribute("data-chat-id") === chatId) {
        existing = rows[i];
      }
    }
    if (existing) {
      existing.classList.add("is-active");
      chatListEl.prepend(existing);
      return;
    }

    var li = document.createElement("li");
    li.className = "keeper-chat-row is-active";
    li.setAttribute("data-chat-id", chatId);

    var a = document.createElement("a");
    a.className = "keeper-chat-link";
    a.setAttribute("href", "/keeper?chat=" + encodeURIComponent(chatId));

    var titleSpan = document.createElement("span");
    titleSpan.className = "keeper-chat-link-title";
    titleSpan.textContent = chatTitle || "New Chat";

    var metaSpan = document.createElement("span");
    metaSpan.className = "keeper-chat-link-meta";
    metaSpan.textContent = "just now";

    a.appendChild(titleSpan);
    a.appendChild(metaSpan);
    li.appendChild(a);

    var delForm = document.createElement("form");
    delForm.className = "keeper-chat-del-form";
    delForm.method = "post";
    var csrf = getCsrfToken();
    delForm.action = appendCsrfToAction("/keeper/chats/" + encodeURIComponent(chatId) + "/delete", csrf);
    var delBtn = document.createElement("button");
    delBtn.type = "submit";
    delBtn.className = "keeper-chat-del-btn";
    delBtn.title = "Delete chat";
    delBtn.textContent = "\u00D7";
    delForm.appendChild(delBtn);
    li.appendChild(delForm);

    chatListEl.prepend(li);
  }

  function buildSourcesDrawer(passages) {
    if (!Array.isArray(passages) || passages.length === 0) return null;
    var details = document.createElement("details");
    details.className = "keeper-sources-drawer";
    var summary = document.createElement("summary");
    summary.textContent = "Sources (" + passages.length + ")";
    details.appendChild(summary);

    var grid = document.createElement("div");
    grid.className = "keeper-cite-grid";
    for (var i = 0; i < passages.length; i++) {
      var item = passages[i];
      var card = document.createElement("div");
      card.className = "keeper-cite-card";

      var meta = document.createElement("div");
      meta.className = "catalog-meta";
      meta.style.marginBottom = "4px";
      var idxPill = document.createElement("span");
      idxPill.className = "pill mono";
      idxPill.textContent = "[" + String(item.index || (i + 1)) + "]";
      meta.appendChild(idxPill);
      var packSpan = document.createElement("span");
      packSpan.textContent = item.pack_title || "";
      meta.appendChild(packSpan);
      if (item.slug) {
        var dot = document.createElement("span");
        dot.textContent = "\u00B7";
        meta.appendChild(dot);
        var slugSpan = document.createElement("span");
        slugSpan.className = "mono";
        slugSpan.textContent = item.slug;
        meta.appendChild(slugSpan);
      }
      card.appendChild(meta);

      var titleDiv = document.createElement("div");
      titleDiv.style.fontWeight = "600";
      titleDiv.style.marginBottom = "4px";
      if (isSafeRelativeHref(item.href)) {
        var link = document.createElement("a");
        link.setAttribute("href", item.href);
        link.textContent = item.title || item.slug || "Source";
        titleDiv.appendChild(link);
      } else {
        titleDiv.textContent = item.title || item.slug || "Source";
      }
      card.appendChild(titleDiv);

      var excerpt = document.createElement("p");
      excerpt.className = "catalog-excerpt";
      excerpt.style.margin = "0";
      excerpt.style.fontSize = "0.82rem";
      excerpt.textContent = item.excerpt || "";
      card.appendChild(excerpt);

      grid.appendChild(card);
    }
    details.appendChild(grid);
    return details;
  }

  function buildSaveBar(question, answer, passages, safetyBanner) {
    var bar = document.createElement("div");
    bar.className = "keeper-save-bar";
    var csrf = getCsrfToken();

    var savedCites = [];
    for (var i = 0; i < passages.length; i++) {
      var p = passages[i];
      savedCites.push({
        index: Number(p.index || (i + 1)),
        pack_title: p.pack_title || "",
        title: p.title || "",
        href: isSafeRelativeHref(p.href) ? p.href : ""
      });
    }
    var citationsJson = JSON.stringify(savedCites);

    var wikiForm = document.createElement("form");
    wikiForm.action = appendCsrfToAction("/keeper/save-wiki", csrf);
    wikiForm.method = "post";
    wikiForm.style.display = "inline";
    addHiddenInput(wikiForm, "question", question);
    addHiddenInput(wikiForm, "answer", answer);
    addHiddenInput(wikiForm, "citations_json", citationsJson);
    addHiddenInput(wikiForm, "safety_banner", safetyBanner && safetyBanner.message ? safetyBanner.message : "");
    var wikiBtn = document.createElement("button");
    wikiBtn.type = "submit";
    wikiBtn.className = "btn btn-sm";
    wikiBtn.textContent = "Save to Local Wiki";
    wikiForm.appendChild(wikiBtn);
    bar.appendChild(wikiForm);

    if (isSignedIn) {
      var target = { pack_id: "keeper", slug: "keeper-note", doc_title: question || "Library Keeper Answer" };
      for (var j = 0; j < passages.length; j++) {
        var pp = passages[j];
        if (pp && pp.pack_id && pp.slug && pp.pack_id !== "local-wiki" && pp.pack_id !== "local-upload") {
          target = { pack_id: pp.pack_id, slug: pp.slug, doc_title: pp.title || question || "Library Keeper Answer" };
          break;
        }
      }
      var noteForm = document.createElement("form");
      noteForm.action = appendCsrfToAction("/keeper/save-note", csrf);
      noteForm.method = "post";
      noteForm.style.display = "inline";
      addHiddenInput(noteForm, "question", question);
      addHiddenInput(noteForm, "answer", answer);
      addHiddenInput(noteForm, "pack_id", target.pack_id);
      addHiddenInput(noteForm, "slug", target.slug);
      addHiddenInput(noteForm, "doc_title", target.doc_title);
      addHiddenInput(noteForm, "citations_json", citationsJson);
      var noteBtn = document.createElement("button");
      noteBtn.type = "submit";
      noteBtn.className = "btn btn-sm";
      noteBtn.textContent = "Save to Margin Notes";
      noteForm.appendChild(noteBtn);
      bar.appendChild(noteForm);
    } else {
      var signLink = document.createElement("a");
      signLink.className = "btn btn-sm";
      signLink.href = "/profiles";
      signLink.textContent = "Sign in to Save to Notes";
      bar.appendChild(signLink);
    }
    return bar;
  }

  var chips = document.querySelectorAll(".keeper-prompt-chip");
  for (var c = 0; c < chips.length; c++) {
    chips[c].addEventListener("click", function () {
      var prompt = this.getAttribute("data-prompt") || "";
      if (!prompt) return;
      input.value = prompt;
      autoResizeInput();
      form.requestSubmit ? form.requestSubmit() : form.submit();
    });
  }

  input.addEventListener("keydown", function (evt) {
    if (evt.key === "Enter" && !evt.shiftKey && !evt.isComposing) {
      evt.preventDefault();
      if (!submitBtn.disabled && input.value.trim()) {
        form.requestSubmit ? form.requestSubmit() : form.submit();
      }
    }
  });

  scrollToBottom();

  form.addEventListener("submit", function (evt) {
    var question = input.value.trim();
    if (!question) return;
    evt.preventDefault();
    clearError();

    if (emptyEl) emptyEl.hidden = true;
    input.value = "";
    autoResizeInput();
    submitBtn.disabled = true;
    if (statusEl) statusEl.textContent = "Searching mounted library...";

    var userArticle = document.createElement("article");
    userArticle.className = "keeper-msg keeper-msg-user";
    var userBubble = document.createElement("div");
    userBubble.className = "keeper-bubble";
    userBubble.textContent = question;
    userArticle.appendChild(userBubble);
    threadEl.appendChild(userArticle);

    var asstArticle = document.createElement("article");
    asstArticle.className = "keeper-msg keeper-msg-assistant";
    var asstHead = document.createElement("div");
    asstHead.className = "keeper-assistant-head";
    asstHead.textContent = "Keeper \u00B7 searching...";
    var asstCard = document.createElement("div");
    asstCard.className = "keeper-assistant-card";
    var bannerSlot = document.createElement("div");
    var bodyEl = document.createElement("div");
    bodyEl.className = "keeper-answer-body";
    var thinkingWrap = document.createElement("span");
    thinkingWrap.className = "keeper-thinking";
    var dot = document.createElement("span");
    dot.className = "keeper-thinking-dot";
    var thinkingTxt = document.createElement("span");
    thinkingTxt.textContent = "Searching mounted library\u2026";
    thinkingWrap.appendChild(dot);
    thinkingWrap.appendChild(thinkingTxt);
    bodyEl.appendChild(thinkingWrap);
    var sourcesSlot = document.createElement("div");
    var actionsSlot = document.createElement("div");
    asstCard.appendChild(bannerSlot);
    asstCard.appendChild(bodyEl);
    asstCard.appendChild(sourcesSlot);
    asstCard.appendChild(actionsSlot);
    asstArticle.appendChild(asstHead);
    asstArticle.appendChild(asstCard);
    threadEl.appendChild(asstArticle);
    scrollToBottom();

    var currentPassages = [];
    var currentSafetyBanner = null;
    var hrefByIndex = {};
    var fullAnswer = "";
    var receivedDone = false;
    var streamFailed = false;
    var renderScheduled = false;
    var rafId = null;

    function flushRender() {
      if (rafId !== null && typeof cancelAnimationFrame === "function") {
        cancelAnimationFrame(rafId);
        rafId = null;
      }
      renderScheduled = false;
      renderAnswerText(bodyEl, fullAnswer, hrefByIndex);
      scrollToBottom();
    }

    function scheduleRender() {
      if (renderScheduled) return;
      if (typeof requestAnimationFrame === "function") {
        renderScheduled = true;
        rafId = requestAnimationFrame(function () {
          rafId = null;
          renderScheduled = false;
          renderAnswerText(bodyEl, fullAnswer, hrefByIndex);
          scrollToBottom();
        });
      } else {
        renderAnswerText(bodyEl, fullAnswer, hrefByIndex);
      }
    }

    var fetchHeaders = {
      "Content-Type": "application/x-www-form-urlencoded",
      "Accept": "text/event-stream"
    };
    var csrf = getCsrfToken();
    if (csrf) fetchHeaders["X-CSRF-Token"] = csrf;

    var params = new URLSearchParams();
    params.set("question", question);
    if (chatIdInput && chatIdInput.value.trim()) {
      params.set("chat_id", chatIdInput.value.trim());
    }

    fetch("/keeper/stream", {
      method: "POST",
      headers: fetchHeaders,
      body: params.toString()
    }).then(function (response) {
      if (!response.ok || !response.body) {
        return response.text().then(function (txt) {
          throw new Error(txt || ("Keeper request failed with HTTP " + response.status));
        });
      }

      thinkingTxt.textContent = "Generating grounded answer\u2026";
      if (statusEl) statusEl.textContent = "Streaming grounded answer...";

      var reader = response.body.getReader();
      var decoder = new TextDecoder("utf-8");
      var buffer = "";

      function hasValidCitation(text, map) {
        if (!text || !map) return false;
        var re = /\[([0-9,\s]+)\]/g;
        var match;
        while ((match = re.exec(text)) !== null) {
          var nums = match[1].split(",");
          for (var i = 0; i < nums.length; i++) {
            var n = Number(nums[i].trim());
            if (n > 0 && map[n]) return true;
          }
        }
        return false;
      }

      function finalizeSuccess() {
        flushRender();
        if (fullAnswer.trim().length > 0) {
          if (currentPassages.length > 0 && !hasValidCitation(fullAnswer, hrefByIndex)) {
            var warn = document.createElement("div");
            warn.className = "form-alert keeper-grounding-note";
            warn.setAttribute("role", "note");
            warn.textContent = "Note: This response does not contain inline [1]\u2013[" + currentPassages.length + "] citations. Claims may not come directly from your mounted packs \u2014 verify in the Sources below.";
            bodyEl.appendChild(warn);
          }
          actionsSlot.replaceChildren(buildSaveBar(question, fullAnswer, currentPassages, currentSafetyBanner));
        }
        if (statusEl) statusEl.textContent = "Enter to send \u00B7 Shift+Enter for new line";
      }

      function handleEvent(eventName, dataLines) {
        if (!dataLines.length) return;
        var payload;
        try {
          payload = JSON.parse(dataLines.join("\n"));
        } catch (_err) {
          return;
        }

        if (eventName === "meta") {
          currentPassages = Array.isArray(payload.passages) ? payload.passages : [];
          currentSafetyBanner = payload.safety_banner || null;
          hrefByIndex = {};
          for (var i = 0; i < currentPassages.length; i++) {
            var p = currentPassages[i];
            if (p && p.index && isSafeRelativeHref(p.href)) {
              hrefByIndex[Number(p.index)] = p.href;
            }
          }
          asstHead.textContent = "Keeper" + (payload.tier ? (" \u00B7 " + payload.tier) : "") + (payload.model ? (" \u00B7 " + payload.model) : "");
          if (modelPill && payload.model) modelPill.textContent = payload.model;

          if (payload.chat_id) {
            if (chatIdInput) chatIdInput.value = payload.chat_id;
            if (chatTitleEl && payload.chat_title) chatTitleEl.textContent = payload.chat_title;
            upsertSidebarChat(payload.chat_id, payload.chat_title || question);
            if (window.history && typeof window.history.replaceState === "function") {
              window.history.replaceState(null, "", "/keeper?chat=" + encodeURIComponent(payload.chat_id));
            }
          }

          if (currentSafetyBanner && currentSafetyBanner.message) {
            var bannerEl = document.createElement("div");
            bannerEl.className = "form-alert keeper-safety-banner";
            bannerEl.setAttribute("role", "note");
            bannerEl.textContent = currentSafetyBanner.message;
            bannerSlot.replaceChildren(bannerEl);
          } else {
            bannerSlot.replaceChildren();
          }

          var drawer = buildSourcesDrawer(currentPassages);
          if (drawer) sourcesSlot.replaceChildren(drawer);
          scrollToBottom();
        } else if (eventName === "token") {
          if (typeof payload.text === "string" && payload.text.length > 0) {
            fullAnswer += payload.text;
            scheduleRender();
          }
        } else if (eventName === "error") {
          streamFailed = true;
          flushRender();
          showError(payload.message || "Keeper streaming error.");
          if (statusEl) statusEl.textContent = "";
        } else if (eventName === "done") {
          receivedDone = true;
          if (!streamFailed) finalizeSuccess();
        }
      }

      function dispatchRawEvent(rawEvent) {
        var lines = rawEvent.split("\n");
        var eventName = "message";
        var dataLines = [];
        for (var i = 0; i < lines.length; i++) {
          var line = lines[i];
          if (!line || line.charAt(0) === ":") continue;
          if (line.indexOf("event:") === 0) {
            eventName = line.slice(6).trim();
          } else if (line.indexOf("data:") === 0) {
            dataLines.push(line.slice(5).trim());
          }
        }
        handleEvent(eventName, dataLines);
      }

      function processBuffer(flushFinal) {
        buffer = buffer.replace(/\r\n/g, "\n");
        var boundary;
        while ((boundary = buffer.indexOf("\n\n")) !== -1) {
          var rawEvent = buffer.slice(0, boundary);
          buffer = buffer.slice(boundary + 2);
          dispatchRawEvent(rawEvent);
        }
        if (flushFinal && buffer.trim().length > 0) {
          dispatchRawEvent(buffer);
          buffer = "";
        }
      }

      function pump() {
        return reader.read().then(function (step) {
          if (step.done) {
            buffer += decoder.decode();
            processBuffer(true);
            if (!streamFailed && !receivedDone) finalizeSuccess();
            return;
          }
          buffer += decoder.decode(step.value, { stream: true });
          processBuffer(false);
          return pump();
        });
      }

      return pump();
    }).catch(function (err) {
      asstArticle.remove();
      showError(err && err.message ? err.message : "Could not reach Library Keeper.");
      if (statusEl) statusEl.textContent = "Enter to send \u00B7 Shift+Enter for new line";
    }).finally(function () {
      submitBtn.disabled = false;
      input.focus();
    });
  });
})();
